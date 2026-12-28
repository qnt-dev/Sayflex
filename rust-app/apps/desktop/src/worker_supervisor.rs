//! Starting the worker processes and keeping them alive.
//!
//! The core executables plus feature-gated workers share one job object and the
//! rules for what to do when one of them dies: whether the exit belongs to the process we are still talking to,
//! whether it happened while Windows was ending the session, and whether it has
//! already failed often enough that restarting it again would be a loop rather
//! than a recovery.
//!
//! Kept apart from the session logic because none of it is about dictation: a
//! worker is a process that must be running, whatever it is running for.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    env,
    error::Error,
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use rust_app_core::worker_stream::JsonWriter;
#[cfg(feature = "screen-translation")]
use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::{
    InputHostCommand, SpeechWorkerCommand, SpeechWorkerEvent, TranslationWorkerCommand,
    TranslationWorkerEvent,
};
#[cfg(feature = "screen-translation")]
use rust_protocol::{OcrLanguagePolicy, OcrWorkerCommand, OcrWorkerEvent, RequestId};
use serde::de::DeserializeOwned;

#[cfg(feature = "screen-translation")]
use crate::ocr_wire::capture_command;
use crate::{
    AudioLevelFrame, RuntimeEvent, WorkerKind, dispatch_runtime_event, record_audio_level,
    speech_backend::{SpeechBackend, SpeechBackendPlan, SpeechBackendPreference},
};

pub(crate) const INPUT_WORKER_EXE: &str = "SayFlex.InputHost.exe";

pub(crate) const SPEECH_WORKER_EXE: &str = "SayFlex.Speech.exe";

pub(crate) const TRANSLATION_WORKER_EXE: &str = "SayFlex.Translation.exe";

#[cfg(feature = "screen-translation")]
pub(crate) const OCR_WORKER_EXE: &str = "SayFlex.Ocr.exe";

pub(crate) const SPEECH_CPU_EXE: &str = "SayFlex.Speech.Cpu.exe";

/// The CPU speech worker built for processors without AVX2 (SSE4.2 level).
pub(crate) const SPEECH_CPU_COMPAT_EXE: &str = "SayFlex.Speech.CpuCompat.exe";

pub(crate) const SPEECH_CUDA_EXE: &str = "SayFlex.Speech.Cuda.exe";

pub(crate) const SPEECH_VULKAN_EXE: &str = "SayFlex.Speech.Vulkan.exe";

pub(crate) const DEV_INPUT_WORKER_EXE: &str = "sayflex-input-host.exe";

pub(crate) const DEV_SPEECH_WORKER_EXE: &str = "sayflex-speech-worker.exe";

pub(crate) const DEV_TRANSLATION_WORKER_EXE: &str = "sayflex-translation-worker.exe";

#[cfg(feature = "screen-translation")]
pub(crate) const DEV_OCR_WORKER_EXE: &str = "sayflex-ocr-worker.exe";

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) const WORKER_RESTART_WINDOW: Duration = Duration::from_secs(60);

pub(crate) const WORKER_STARTUP_STABILITY: Duration = Duration::from_secs(2);

// The Ready reply includes a disk inventory that can rehash several gigabytes
// when verification receipts are missing or stale.
const WORKER_STARTUP_DEADLINE: Duration = Duration::from_secs(300);
const SPEECH_MODEL_PREPARE_DEADLINE: Duration = Duration::from_secs(300);
pub(crate) const TRANSLATION_MODEL_PREPARE_DEADLINE: Duration = Duration::from_secs(300);
/// A hard disk.
const SLOW_DISK_BYTES_PER_SECOND: u64 = 100_000_000;

pub(crate) static NEXT_WORKER_INSTANCE: AtomicU64 = AtomicU64::new(1);

pub(crate) struct WorkerProcess {
    pub(crate) child: Child,
    pub(crate) instance_id: u64,
    started_at: Instant,
    startup: Option<WorkerStartup>,
    speech_model_prepare: SpeechModelPrepareWatchdog,
    translation_model_prepare: TranslationModelPrepareWatchdog,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StartupState {
    #[default]
    Unarmed,
    Waiting(Instant),
    Ready(Instant),
    Closed {
        ready_since: Option<Instant>,
    },
}

#[derive(Clone, Copy, Debug, Default)]
struct WorkerStartup {
    state: StartupState,
    is_retry: bool,
}

impl WorkerStartup {
    fn begin(&mut self, now: Instant) {
        if self.state == StartupState::Unarmed {
            self.state = StartupState::Waiting(now + WORKER_STARTUP_DEADLINE);
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.state, StartupState::Waiting(deadline) if now >= deadline)
    }

    fn admit_event(&mut self, compatible_ready: bool, now: Instant) -> bool {
        if matches!(self.state, StartupState::Closed { .. }) || self.is_expired(now) {
            return false;
        }
        if compatible_ready && !self.has_replied() {
            self.state = StartupState::Ready(now);
        }
        true
    }

    fn close(&mut self) {
        self.state = StartupState::Closed {
            ready_since: self.ready_since(),
        };
    }

    fn ready_since(&self) -> Option<Instant> {
        match self.state {
            StartupState::Ready(when) => Some(when),
            StartupState::Closed { ready_since } => ready_since,
            StartupState::Unarmed | StartupState::Waiting(_) => None,
        }
    }

    fn has_replied(&self) -> bool {
        self.ready_since().is_some()
    }

    fn inherit_retry(&mut self, previous: Option<Self>) {
        self.is_retry = previous.is_some_and(|startup| !startup.has_replied());
    }
}

#[derive(Debug, Default)]
enum SpeechModelPrepareWatchdog {
    #[default]
    Idle,
    Waiting {
        catalog_id: String,
        deadline: Instant,
    },
    TimedOut,
}

impl SpeechModelPrepareWatchdog {
    fn observe(&mut self, event: &SpeechWorkerEvent, now: Instant) {
        match event {
            SpeechWorkerEvent::ModelPrepareStarted { catalog_id } => {
                *self = Self::Waiting {
                    catalog_id: catalog_id.clone(),
                    deadline: now + SPEECH_MODEL_PREPARE_DEADLINE,
                };
            }
            SpeechWorkerEvent::ModelReady { catalog_id, .. } if matches!(&*self, Self::Waiting { catalog_id: waiting, .. } if waiting == catalog_id) =>
            {
                *self = Self::Idle;
            }
            SpeechWorkerEvent::Failed {
                session_id: None,
                code,
                ..
            } if matches!(code.as_str(), "model_prepare" | "model_load")
                && matches!(self, Self::Waiting { .. }) =>
            {
                // Both prepare paths emit this error from the same serial
                // inference actor that announces the start.
                *self = Self::Idle;
            }
            _ => {}
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        matches!(self, Self::Waiting { deadline, .. } if now >= *deadline)
    }
}

#[derive(Debug, Default)]
struct TranslationModelPrepareWatchdog {
    latest_operation_id: Option<u64>,
    ready_seen: bool,
    finished_at: Option<Instant>,
    state: TranslationModelPrepareState,
}

#[derive(Debug, Default)]
enum TranslationModelPrepareState {
    #[default]
    Idle,
    Waiting {
        deadline: Instant,
        received_bytes: HashMap<(String, u64), u64>,
    },
    TimedOut,
}

impl TranslationModelPrepareWatchdog {
    fn observe(&mut self, event: &TranslationWorkerEvent, now: Instant) -> bool {
        if matches!(self.state, TranslationModelPrepareState::TimedOut) {
            return false;
        }
        if let TranslationWorkerEvent::ModelPreparationFinished { operation_id } = event
            && self.latest_operation_id == Some(*operation_id)
        {
            // The UI can receive a terminal event just before its next timer
            // tick. Once the operation has ended there is nothing to stop.
            self.state = TranslationModelPrepareState::Idle;
            self.finished_at = Some(now);
            return false;
        }
        // An event delivered after expiration must not reopen an operation
        // before the supervisor's next watchdog tick.
        if self.is_expired(now) {
            return false;
        }
        match event {
            TranslationWorkerEvent::ModelPreparationStarted { operation_id }
                if self
                    .latest_operation_id
                    .is_none_or(|latest| *operation_id > latest) =>
            {
                self.latest_operation_id = Some(*operation_id);
                self.state = TranslationModelPrepareState::Waiting {
                    deadline: now + TRANSLATION_MODEL_PREPARE_DEADLINE,
                    received_bytes: HashMap::new(),
                };
            }
            TranslationWorkerEvent::ModelDownloadProgress {
                catalog_id,
                downloaded_bytes,
                total_bytes,
                preparation_id: Some(operation_id),
            } if self.latest_operation_id == Some(*operation_id) && *downloaded_bytes > 0 => {
                if let TranslationModelPrepareState::Waiting {
                    deadline,
                    received_bytes,
                } = &mut self.state
                {
                    // A retry or a phase handing over at the same byte count
                    // does not show that the installer is still making progress.
                    let highest = received_bytes
                        .entry((catalog_id.clone(), *total_bytes))
                        .or_default();
                    if *downloaded_bytes > *highest {
                        *highest = *downloaded_bytes;
                        *deadline = now + TRANSLATION_MODEL_PREPARE_DEADLINE;
                        if *downloaded_bytes >= *total_bytes {
                            // The worker now reads the whole model twice without
                            // a report: for its checksum, and to load it.
                            *deadline +=
                                Duration::from_secs(2 * *total_bytes / SLOW_DISK_BYTES_PER_SECOND);
                        }
                        return true;
                    }
                }
            }
            TranslationWorkerEvent::Ready {
                protocol_version, ..
            } if *protocol_version == rust_protocol::PROTOCOL_VERSION && !self.ready_seen => {
                self.ready_seen = true;
                if let TranslationModelPrepareState::Waiting { deadline, .. } = &mut self.state {
                    // The initial inventory can take time before local model
                    // preparation begins. This boundary can renew once.
                    *deadline = now + TRANSLATION_MODEL_PREPARE_DEADLINE;
                }
            }
            _ => {}
        }
        false
    }

    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.state, TranslationModelPrepareState::Waiting { deadline, .. } if now >= deadline)
    }

    fn blocks_request_watchdog(&self, now: Instant) -> bool {
        !matches!(self.state, TranslationModelPrepareState::Idle)
            || self.finished_at.is_some_and(|finished| {
                now.saturating_duration_since(finished) < crate::TRANSLATION_DEADLINE
            })
    }
}

pub(crate) struct InitialWorkers {
    pub(crate) job: rust_platform_windows::WorkerJob,
    pub(crate) input_child: WorkerProcess,
    pub(crate) input: JsonWriter,
    pub(crate) speech_child: WorkerProcess,
    pub(crate) speech: JsonWriter,
    pub(crate) speech_backends: SpeechBackendPlan,
    pub(crate) translation_child: WorkerProcess,
    pub(crate) translation: JsonWriter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerLifecycle {
    Running,
    SessionEnding,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartupSessionPhase {
    Running,
    Query,
    Confirmed,
}

pub(crate) struct StartupSessionGate {
    pub(crate) phase: Mutex<StartupSessionPhase>,
    pub(crate) changed: Condvar,
}

impl StartupSessionGate {
    pub(crate) fn new() -> Self {
        Self {
            phase: Mutex::new(StartupSessionPhase::Running),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn observe(&self, event: rust_platform_windows::SessionEndEvent) {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *phase = match event {
            rust_platform_windows::SessionEndEvent::Query => StartupSessionPhase::Query,
            rust_platform_windows::SessionEndEvent::Confirmed => StartupSessionPhase::Confirmed,
            rust_platform_windows::SessionEndEvent::Cancelled => StartupSessionPhase::Running,
        };
        self.changed.notify_all();
    }

    pub(crate) fn wait_until_worker_start_is_allowed(&self) -> bool {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match *phase {
                StartupSessionPhase::Confirmed => return false,
                StartupSessionPhase::Running if !rust_platform_windows::session_is_ending() => {
                    return true;
                }
                StartupSessionPhase::Running | StartupSessionPhase::Query => {
                    phase = self
                        .changed
                        .wait(phase)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionEventRouteState {
    pub(crate) runtime_ready: bool,
    pub(crate) pending: Vec<rust_platform_windows::SessionEndEvent>,
}

pub(crate) struct SessionEventRouter {
    pub(crate) startup_gate: Arc<StartupSessionGate>,
    pub(crate) state: Mutex<SessionEventRouteState>,
}

impl SessionEventRouter {
    pub(crate) fn new(startup_gate: Arc<StartupSessionGate>) -> Self {
        Self {
            startup_gate,
            state: Mutex::new(SessionEventRouteState::default()),
        }
    }

    pub(crate) fn receive(&self, event: rust_platform_windows::SessionEndEvent) {
        self.startup_gate.observe(event);
        let should_dispatch = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.runtime_ready {
                true
            } else {
                state.pending.push(event);
                false
            }
        };
        if should_dispatch {
            dispatch_runtime_event(RuntimeEvent::SessionEnd(event));
        }
    }

    pub(crate) fn attach_runtime(&self) {
        let pending = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.runtime_ready = true;
            std::mem::take(&mut state.pending)
        };
        for event in pending {
            dispatch_runtime_event(RuntimeEvent::SessionEnd(event));
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RestartAttempt {
    pub(crate) at: Instant,
    pub(crate) startup_failure: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DeferredWorkerExit {
    pub(crate) kind: WorkerKind,
    pub(crate) instance_id: u64,
    pub(crate) exit: rust_platform_windows::ProcessExit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerRecovery {
    Restarted,
    Deferred,
    Stopping,
    Stale,
}

#[cfg(feature = "screen-translation")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OcrRequestState {
    Running,
    CancelRequested,
    #[default]
    Terminated,
}

#[cfg(feature = "screen-translation")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveOcrRequest {
    request_id: rust_protocol::RequestId,
    instance_id: u64,
    state: OcrRequestState,
}

#[cfg(feature = "screen-translation")]
#[derive(Debug, Default)]
pub(crate) struct OcrRequestOwner {
    active: Option<ActiveOcrRequest>,
}

#[cfg(feature = "screen-translation")]
impl OcrRequestOwner {
    fn start(&mut self, request_id: rust_protocol::RequestId, instance_id: u64) {
        self.active = Some(ActiveOcrRequest {
            request_id,
            instance_id,
            state: OcrRequestState::Running,
        });
    }

    fn request_cancel(&mut self, request_id: rust_protocol::RequestId) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.request_id == request_id)
        else {
            return false;
        };
        active.state = OcrRequestState::CancelRequested;
        true
    }

    fn terminate(&mut self, request_id: rust_protocol::RequestId, instance_id: u64) -> bool {
        if !self.watchdog_is_current(request_id, instance_id) {
            return false;
        }
        self.active = None;
        true
    }

    fn abandon_instance(&mut self, instance_id: u64) -> Option<rust_protocol::RequestId> {
        if self
            .active
            .is_none_or(|active| active.instance_id != instance_id)
        {
            return None;
        }
        self.active.take().map(|active| active.request_id)
    }

    fn active_request_id(&self) -> Option<rust_protocol::RequestId> {
        self.active.map(|active| active.request_id)
    }

    fn watchdog_is_current(&self, request_id: rust_protocol::RequestId, instance_id: u64) -> bool {
        self.active.is_some_and(|active| {
            active.request_id == request_id && active.instance_id == instance_id
        })
    }

    #[cfg(test)]
    fn state(&self) -> OcrRequestState {
        self.active
            .map_or(OcrRequestState::Terminated, |active| active.state)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestartPolicyDecision {
    Restart,
    Defer,
    Stop,
    Stale,
    RejectRepeatedStartupFailure,
    RejectRepeatedHandshakeFailure,
    RejectRateLimit,
}

pub(crate) struct Workers {
    pub(crate) _job: rust_platform_windows::WorkerJob,
    pub(crate) input: JsonWriter,
    pub(crate) speech: JsonWriter,
    pub(crate) translation: JsonWriter,
    #[cfg(feature = "screen-translation")]
    pub(crate) ocr: RefCell<Option<JsonWriter>>,
    pub(crate) input_child: RefCell<WorkerProcess>,
    pub(crate) speech_child: RefCell<WorkerProcess>,
    pub(crate) speech_backends: RefCell<SpeechBackendPlan>,
    pub(crate) translation_child: RefCell<WorkerProcess>,
    #[cfg(feature = "screen-translation")]
    pub(crate) ocr_child: RefCell<Option<WorkerProcess>>,
    #[cfg(feature = "screen-translation")]
    pub(crate) ocr_request: RefCell<OcrRequestOwner>,
    pub(crate) lifecycle: Cell<WorkerLifecycle>,
    pub(crate) restart_attempts: RefCell<HashMap<WorkerKind, Vec<RestartAttempt>>>,
    pub(crate) deferred_exits: RefCell<HashMap<WorkerKind, DeferredWorkerExit>>,
}

impl Workers {
    fn startup_worker_process(&self, kind: WorkerKind) -> Option<&RefCell<WorkerProcess>> {
        match kind {
            WorkerKind::Speech => Some(&self.speech_child),
            WorkerKind::Translation => Some(&self.translation_child),
            _ => None,
        }
    }

    pub(crate) fn begin_worker_startup(&self, kind: WorkerKind) {
        if let Some(slot) = self.startup_worker_process(kind)
            && let Some(startup) = slot.borrow_mut().startup.as_mut()
        {
            startup.begin(Instant::now());
        }
    }

    pub(crate) fn admit_worker_startup_event(
        &self,
        kind: WorkerKind,
        instance_id: u64,
        compatible_ready: bool,
    ) -> bool {
        let Some(slot) = self.startup_worker_process(kind) else {
            return true;
        };
        let mut process = slot.borrow_mut();
        process.instance_id == instance_id
            && process
                .startup
                .as_mut()
                .is_none_or(|startup| startup.admit_event(compatible_ready, Instant::now()))
    }

    pub(crate) fn observe_speech_model_prepare(&self, instance_id: u64, event: &SpeechWorkerEvent) {
        let mut process = self.speech_child.borrow_mut();
        if process.instance_id == instance_id {
            process.speech_model_prepare.observe(event, Instant::now());
        }
    }

    pub(crate) fn observe_translation_model_prepare(
        &self,
        instance_id: u64,
        event: &TranslationWorkerEvent,
    ) -> bool {
        let mut process = self.translation_child.borrow_mut();
        process.instance_id == instance_id
            && process
                .translation_model_prepare
                .observe(event, Instant::now())
    }

    pub(crate) fn translation_prepare_interrupted(&self, instance_id: u64) -> bool {
        let process = self.translation_child.borrow();
        process.instance_id == instance_id
            && !matches!(
                process.translation_model_prepare.state,
                TranslationModelPrepareState::Idle
            )
    }

    pub(crate) fn translation_preparation_in_progress(&self) -> bool {
        !matches!(
            self.translation_child
                .borrow()
                .translation_model_prepare
                .state,
            TranslationModelPrepareState::Idle
        )
    }

    pub(crate) fn terminate_stalled_process(
        &self,
        kind: WorkerKind,
        now: Instant,
        request_stalled: bool,
        speech_model_can_recover: bool,
    ) -> Result<(), String> {
        if self.lifecycle.get() != WorkerLifecycle::Running
            || rust_platform_windows::session_is_ending()
        {
            return Ok(());
        }
        let Some(slot) = self.startup_worker_process(kind) else {
            return Ok(());
        };
        let mut process = slot.borrow_mut();
        let startup_stalled = process
            .startup
            .is_some_and(|startup| startup.is_expired(now));
        let speech_model_stalled = kind == WorkerKind::Speech
            && speech_model_can_recover
            && process.speech_model_prepare.is_expired(now);
        let translation_model_stalled =
            kind == WorkerKind::Translation && process.translation_model_prepare.is_expired(now);
        // A request can be waiting behind a model operation in the worker.
        // Give it time to finish after the operation frees the shared state.
        let request_stalled = request_stalled
            && (kind != WorkerKind::Translation
                || !process
                    .translation_model_prepare
                    .blocks_request_watchdog(now));
        if (startup_stalled || request_stalled || speech_model_stalled || translation_model_stalled)
            && process
                .child
                .try_wait()
                .map_err(|error| error.to_string())?
                .is_none()
        {
            process.child.kill().map_err(|error| error.to_string())?;
            if let Some(startup) = process.startup.as_mut() {
                startup.close();
            }
            let stage = if speech_model_stalled {
                process.speech_model_prepare = SpeechModelPrepareWatchdog::TimedOut;
                "speech_model_prepare"
            } else if translation_model_stalled {
                process.translation_model_prepare.state = TranslationModelPrepareState::TimedOut;
                "translation_model_prepare"
            } else if startup_stalled {
                "startup"
            } else {
                "request"
            };
            rust_app_core::diagnostics::log_line(&format!(
                "worker kind={kind:?} instance={} watchdog=expired stage={stage}",
                process.instance_id,
            ));
        }
        Ok(())
    }

    pub(crate) fn speech_pid(&self) -> u32 {
        self.speech_child.borrow().child.id()
    }

    pub(crate) fn translation_pid(&self) -> u32 {
        self.translation_child.borrow().child.id()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn ocr_pid(&self) -> Option<u32> {
        self.ocr_child
            .borrow()
            .as_ref()
            .map(|process| process.child.id())
    }

    #[cfg(not(feature = "screen-translation"))]
    pub(crate) fn ocr_pid(&self) -> Option<u32> {
        None
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn ocr_busy(&self) -> bool {
        self.ocr_request.borrow().active_request_id().is_some()
    }

    #[cfg(not(feature = "screen-translation"))]
    pub(crate) fn ocr_busy(&self) -> bool {
        false
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn unload_ocr(&self, cause: &'static str) -> Result<bool, String> {
        if self.ocr_request.borrow().active.is_some() {
            return Err("OCR is processing a screen translation".to_owned());
        }
        if self.ocr.borrow().is_none() && self.ocr_child.borrow().is_none() {
            return Ok(false);
        }

        let send_error = self
            .ocr
            .borrow()
            .as_ref()
            .and_then(|writer| writer.send(&OcrWorkerCommand::Shutdown).err());
        let forced = {
            let mut process_slot = self.ocr_child.borrow_mut();
            match process_slot.as_mut() {
                Some(process) => {
                    terminate_child_bounded(&mut process.child, Duration::from_millis(750))
                        .map_err(|error| error.to_string())?
                }
                None => false,
            }
        };

        // Do not publish "unloaded" and do not permit ensure_ocr() to spawn a
        // replacement until the old process has definitely exited and has been
        // reaped. Its reader-thread exit notification becomes stale only now.
        self.ocr.borrow_mut().take();
        self.ocr_child.borrow_mut().take();
        self.ocr_request.borrow_mut().active.take();
        rust_app_core::diagnostics::log_line(&format!(
            "ocr_worker lifecycle=unloaded cause={cause} forced={forced} shutdown_send_failed={}",
            send_error.is_some()
        ));
        Ok(true)
    }

    #[cfg(not(feature = "screen-translation"))]
    pub(crate) fn unload_ocr(&self, _cause: &'static str) -> Result<bool, String> {
        Ok(false)
    }

    pub(crate) fn shutdown(&self) {
        if self.lifecycle.replace(WorkerLifecycle::Stopping) == WorkerLifecycle::Stopping {
            return;
        }
        rust_app_core::diagnostics::log_line("desktop lifecycle=stopping workers");
        // Stop any installation first: it holds its worker's installer thread,
        // and a partial download is resumed rather than lost.
        let _ = self.speech.send(&SpeechWorkerCommand::CancelModelInstall);
        let _ = self
            .translation
            .send(&TranslationWorkerCommand::CancelModelInstall);
        let _ = self.input.send(&InputHostCommand::Shutdown);
        let _ = self.speech.send(&SpeechWorkerCommand::Shutdown);
        let _ = self.translation.send(&TranslationWorkerCommand::Shutdown);
        #[cfg(feature = "screen-translation")]
        if let Some(ocr) = self.ocr.borrow().as_ref() {
            let _ = ocr.send(&OcrWorkerCommand::Shutdown);
        }
    }

    pub(crate) fn begin_session_end(&self) {
        if self.lifecycle.get() == WorkerLifecycle::Running {
            self.lifecycle.set(WorkerLifecycle::SessionEnding);
            rust_app_core::diagnostics::log_line("desktop lifecycle=session_end_query");
        }
    }

    pub(crate) fn confirm_session_end(&self) {
        rust_app_core::diagnostics::log_line("desktop lifecycle=session_end_confirmed");
        self.shutdown();
    }

    pub(crate) fn cancel_session_end(&self) -> Vec<DeferredWorkerExit> {
        if self.lifecycle.get() != WorkerLifecycle::SessionEnding {
            return Vec::new();
        }
        self.lifecycle.set(WorkerLifecycle::Running);
        rust_app_core::diagnostics::log_line("desktop lifecycle=session_end_cancelled");
        self.deferred_exits
            .borrow_mut()
            .drain()
            .map(|(_, exit)| exit)
            .collect()
    }

    pub(crate) fn is_current_instance(&self, kind: WorkerKind, instance_id: u64) -> bool {
        match kind {
            WorkerKind::Input => self.input_child.borrow().instance_id == instance_id,
            WorkerKind::Speech => self.speech_child.borrow().instance_id == instance_id,
            WorkerKind::Translation => self.translation_child.borrow().instance_id == instance_id,
            #[cfg(feature = "screen-translation")]
            WorkerKind::Ocr => self
                .ocr_child
                .borrow()
                .as_ref()
                .is_some_and(|process| process.instance_id == instance_id),
        }
    }

    pub(crate) fn active_speech_backend(&self) -> SpeechBackend {
        self.speech_backends.borrow().active()
    }

    pub(crate) fn speech_backend_preference(&self) -> SpeechBackendPreference {
        self.speech_backends.borrow().preference()
    }

    pub(crate) fn mark_speech_backend_ready(
        &self,
        reported: &str,
    ) -> Result<SpeechBackend, String> {
        self.speech_backends.borrow_mut().mark_verified(reported)
    }

    pub(crate) fn fallback_speech_backend(&self, reason: &str) -> Result<SpeechBackend, String> {
        loop {
            let previous = self.active_speech_backend();
            let next = self
                .speech_backends
                .borrow_mut()
                .reject_active_and_advance()
                .ok_or_else(|| {
                    format!(
                        "all installed speech backends failed; last backend was {}",
                        previous.display_name()
                    )
                })?;
            rust_app_core::diagnostics::log_line(&format!(
                "speech_backend preference={} rejected={} selected={} reason={reason}",
                self.speech_backend_preference().label(),
                previous.name(),
                next.name(),
            ));
            match spawn_speech_worker(&self._job, next) {
                Ok((child, writer)) => {
                    self.speech.replace_with(writer);
                    replace_process(&self.speech_child, child);
                    self.restart_attempts
                        .borrow_mut()
                        .remove(&WorkerKind::Speech);
                    return Ok(next);
                }
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "speech_backend selected={} spawn=failed error={error}",
                        next.name()
                    ));
                }
            }
        }
    }

    pub(crate) fn switch_speech_backend(
        &self,
        preference: SpeechBackendPreference,
    ) -> Result<SpeechBackend, String> {
        let mut plan = speech_backend_plan(preference)?;
        loop {
            let backend = plan.active();
            match spawn_speech_worker(&self._job, backend) {
                Ok((child, writer)) => {
                    self.speech.replace_with(writer);
                    replace_process(&self.speech_child, child);
                    *self.speech_backends.borrow_mut() = plan;
                    self.restart_attempts
                        .borrow_mut()
                        .remove(&WorkerKind::Speech);
                    rust_app_core::diagnostics::log_line(&format!(
                        "speech_backend preference={} selected={} reason=user_selection",
                        preference.label(),
                        backend.name()
                    ));
                    return Ok(backend);
                }
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "speech_backend preference={} selected={} spawn=failed error={error}",
                        preference.label(),
                        backend.name()
                    ));
                    if plan.reject_active_and_advance().is_none() {
                        return Err(format!(
                            "no speech backend could start for the {} preference",
                            preference.label()
                        ));
                    }
                }
            }
        }
    }

    /// Forgets an OCR process that ended and was not started again, so that the
    /// next capture starts a new one.
    #[cfg(feature = "screen-translation")]
    pub(crate) fn forget_ocr(&self, instance_id: u64) {
        if self.is_current_instance(WorkerKind::Ocr, instance_id) {
            self.ocr.borrow_mut().take();
            self.ocr_child.borrow_mut().take();
        }
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn ensure_ocr(&self) -> Result<(), String> {
        if self.ocr.borrow().is_some() {
            return Ok(());
        }
        if self.lifecycle.get() != WorkerLifecycle::Running
            || rust_platform_windows::session_is_ending()
        {
            return Err("OCR cannot start while the session is ending".to_owned());
        }
        let (child, writer) = spawn_ocr_worker(&self._job).map_err(|error| error.to_string())?;
        *self.ocr_child.borrow_mut() = Some(child);
        *self.ocr.borrow_mut() = Some(writer);
        rust_app_core::diagnostics::log_line("ocr_worker lifecycle=spawned_lazily");
        Ok(())
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn send_ocr_capture(
        &self,
        request_id: RequestId,
        language_policy: OcrLanguagePolicy,
        frame: Arc<RgbaFrame>,
    ) -> Result<(), String> {
        self.ensure_ocr()?;
        let instance_id = self
            .current_ocr_instance_id()
            .ok_or_else(|| "OCR worker process is unavailable".to_owned())?;
        let writer = self.ocr.borrow();
        let writer = writer
            .as_ref()
            .ok_or_else(|| "OCR worker is unavailable".to_owned())?;
        self.ocr_request.borrow_mut().start(request_id, instance_id);
        let send_result = writer.send_streamed(capture_command(request_id, language_policy, frame));
        if let Err(error) = send_result {
            self.complete_ocr_request(request_id, instance_id);
            return Err(error.to_string());
        }
        Ok(())
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn cancel_ocr(&self, request_id: RequestId) -> Result<(), String> {
        if let Some(writer) = self.ocr.borrow().as_ref() {
            self.ocr_request.borrow_mut().request_cancel(request_id);
            writer
                .send(&OcrWorkerCommand::Cancel { request_id })
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn complete_ocr_request(
        &self,
        request_id: rust_protocol::RequestId,
        instance_id: u64,
    ) -> bool {
        self.ocr_request
            .borrow_mut()
            .terminate(request_id, instance_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn abandon_active_ocr_request(
        &self,
        instance_id: u64,
    ) -> Option<rust_protocol::RequestId> {
        self.ocr_request.borrow_mut().abandon_instance(instance_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn current_ocr_instance_id(&self) -> Option<u64> {
        self.ocr_child
            .borrow()
            .as_ref()
            .map(|process| process.instance_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn terminate_stalled_ocr(
        &self,
        request_id: rust_protocol::RequestId,
        instance_id: u64,
    ) -> Result<bool, String> {
        let Some(current_instance) = self.current_ocr_instance_id() else {
            return Ok(false);
        };
        if current_instance != instance_id
            || !self
                .ocr_request
                .borrow()
                .watchdog_is_current(request_id, instance_id)
        {
            return Ok(false);
        }
        let mut process_slot = self.ocr_child.borrow_mut();
        let Some(process) = process_slot.as_mut() else {
            return Ok(false);
        };
        if process
            .child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            process.child.kill().map_err(|error| error.to_string())?;
        }
        self.ocr_request
            .borrow_mut()
            .terminate(request_id, instance_id);
        Ok(true)
    }

    pub(crate) fn recover(
        &self,
        kind: WorkerKind,
        instance_id: u64,
        exit: rust_platform_windows::ProcessExit,
    ) -> Result<WorkerRecovery, String> {
        let startup = self.startup_worker_process(kind).and_then(|slot| {
            let mut process = slot.borrow_mut();
            if process.instance_id != instance_id {
                return None;
            }
            let startup = process.startup.as_mut()?;
            startup.close();
            Some(*startup)
        });
        if kind == WorkerKind::Speech {
            let lifecycle = if rust_platform_windows::session_is_ending()
                && self.lifecycle.get() == WorkerLifecycle::Running
            {
                self.lifecycle.set(WorkerLifecycle::SessionEnding);
                WorkerLifecycle::SessionEnding
            } else {
                self.lifecycle.get()
            };
            if !self.is_current_instance(kind, instance_id) {
                return Ok(WorkerRecovery::Stale);
            }
            match lifecycle {
                WorkerLifecycle::SessionEnding => {
                    self.deferred_exits.borrow_mut().insert(
                        kind,
                        DeferredWorkerExit {
                            kind,
                            instance_id,
                            exit,
                        },
                    );
                    return Ok(WorkerRecovery::Deferred);
                }
                WorkerLifecycle::Stopping => return Ok(WorkerRecovery::Stopping),
                WorkerLifecycle::Running => {}
            }
            if matches!(
                &self.speech_child.borrow().speech_model_prepare,
                SpeechModelPrepareWatchdog::TimedOut
            ) {
                // The worker replied to Initialize, so the handshake retry
                // budget cannot cap repeated native preparation stalls.
                self.fallback_speech_backend("model_prepare_timed_out")?;
                return Ok(WorkerRecovery::Restarted);
            }
            let started_at = self.speech_child.borrow().started_at;
            let decision = decide_worker_restart(
                lifecycle,
                true,
                exit,
                startup,
                self.restart_attempts.borrow_mut().entry(kind).or_default(),
                Instant::now(),
                Some(started_at),
            );
            let backend = self.active_speech_backend();
            if decision == RestartPolicyDecision::Restart {
                match spawn_speech_worker(&self._job, backend) {
                    Ok((mut child, writer)) => {
                        if let Some(replacement_startup) = child.startup.as_mut() {
                            replacement_startup.inherit_retry(startup);
                        }
                        self.speech.replace_with(writer);
                        replace_process(&self.speech_child, child);
                        return Ok(WorkerRecovery::Restarted);
                    }
                    Err(error) => rust_app_core::diagnostics::log_line(&format!(
                        "speech_backend selected={} restart=failed error={error}",
                        backend.name(),
                    )),
                }
            }
            let reason = if decision == RestartPolicyDecision::RejectRepeatedHandshakeFailure {
                "worker_startup_exhausted"
            } else {
                "worker_restart_exhausted"
            };
            self.fallback_speech_backend(reason)?;
            return Ok(WorkerRecovery::Restarted);
        }
        let lifecycle = if rust_platform_windows::session_is_ending()
            && self.lifecycle.get() == WorkerLifecycle::Running
        {
            self.lifecycle.set(WorkerLifecycle::SessionEnding);
            WorkerLifecycle::SessionEnding
        } else {
            self.lifecycle.get()
        };
        let now = Instant::now();
        let decision = {
            let mut attempts = self.restart_attempts.borrow_mut();
            let attempts = attempts.entry(kind).or_default();
            decide_worker_restart(
                lifecycle,
                self.is_current_instance(kind, instance_id),
                exit,
                startup,
                attempts,
                now,
                None,
            )
        };
        match decision {
            RestartPolicyDecision::Stale => return Ok(WorkerRecovery::Stale),
            RestartPolicyDecision::Stop => return Ok(WorkerRecovery::Stopping),
            RestartPolicyDecision::Defer => {
                self.deferred_exits.borrow_mut().insert(
                    kind,
                    DeferredWorkerExit {
                        kind,
                        instance_id,
                        exit,
                    },
                );
                return Ok(WorkerRecovery::Deferred);
            }
            RestartPolicyDecision::RejectRepeatedStartupFailure => {
                return Err(format!(
                    "{kind:?} worker failed during startup twice within one minute"
                ));
            }
            RestartPolicyDecision::RejectRepeatedHandshakeFailure => {
                return Err(format!(
                    "{kind:?} worker failed to become ready after restart"
                ));
            }
            RestartPolicyDecision::RejectRateLimit => {
                return Err(format!(
                    "{kind:?} worker stopped at least three times in one minute"
                ));
            }
            RestartPolicyDecision::Restart => {}
        }

        match kind {
            WorkerKind::Input => {
                let (child, writer) = spawn_worker(
                    &self._job,
                    WorkerKind::Input,
                    INPUT_WORKER_EXE,
                    RuntimeEvent::input,
                )
                .map_err(|error| error.to_string())?;
                self.input.replace_with(writer);
                replace_process(&self.input_child, child);
            }
            WorkerKind::Speech => unreachable!("speech recovery is handled before generic policy"),
            WorkerKind::Translation => {
                let (mut child, writer) = spawn_worker(
                    &self._job,
                    WorkerKind::Translation,
                    TRANSLATION_WORKER_EXE,
                    RuntimeEvent::translation,
                )
                .map_err(|error| error.to_string())?;
                if let Some(replacement_startup) = child.startup.as_mut() {
                    replacement_startup.inherit_retry(startup);
                }
                self.translation.replace_with(writer);
                replace_process(&self.translation_child, child);
            }
            #[cfg(feature = "screen-translation")]
            WorkerKind::Ocr => {
                let (child, writer) =
                    spawn_ocr_worker(&self._job).map_err(|error| error.to_string())?;
                *self.ocr.borrow_mut() = Some(writer);
                replace_optional_process(&self.ocr_child, child);
            }
        }
        Ok(WorkerRecovery::Restarted)
    }
}

#[cfg(feature = "screen-translation")]
#[cfg(test)]
fn ocr_watchdog_is_current(
    active_request: Option<rust_protocol::RequestId>,
    current_instance: u64,
    watchdog_request: rust_protocol::RequestId,
    watchdog_instance: u64,
) -> bool {
    active_request == Some(watchdog_request) && current_instance == watchdog_instance
}

fn decide_worker_restart(
    lifecycle: WorkerLifecycle,
    current_instance: bool,
    exit: rust_platform_windows::ProcessExit,
    startup: Option<WorkerStartup>,
    attempts: &mut Vec<RestartAttempt>,
    now: Instant,
    speech_started_at: Option<Instant>,
) -> RestartPolicyDecision {
    if !current_instance {
        return RestartPolicyDecision::Stale;
    }
    match lifecycle {
        WorkerLifecycle::SessionEnding => return RestartPolicyDecision::Defer,
        WorkerLifecycle::Stopping => return RestartPolicyDecision::Stop,
        WorkerLifecycle::Running => {}
    }

    let recent = |attempt: &RestartAttempt| now.duration_since(attempt.at) < WORKER_RESTART_WINDOW;
    if let Some(started_at) = speech_started_at {
        // Speech retries stay charged until one instance runs a full window
        // after its first Ready. Use the exit monitor's uptime so a delayed
        // notification or Windows session-end deferral cannot clear the budget.
        let ran_healthy = startup
            .and_then(|startup| startup.ready_since())
            .is_some_and(|ready| {
                exit.uptime.saturating_sub(ready.duration_since(started_at))
                    >= WORKER_RESTART_WINDOW
            });
        if ran_healthy {
            attempts.clear();
        }
    } else {
        attempts.retain(recent);
    }
    // A worker can wait for Ready longer than the rolling restart window.
    if startup.is_some_and(|startup| startup.is_retry && !startup.has_replied()) {
        return RestartPolicyDecision::RejectRepeatedHandshakeFailure;
    }
    let startup_failure = exit.uptime < WORKER_STARTUP_STABILITY;
    if startup_failure
        && attempts
            .iter()
            .any(|attempt| attempt.startup_failure && recent(attempt))
    {
        return RestartPolicyDecision::RejectRepeatedStartupFailure;
    }
    if attempts.len() >= 3 {
        return RestartPolicyDecision::RejectRateLimit;
    }
    attempts.push(RestartAttempt {
        at: now,
        startup_failure,
    });
    RestartPolicyDecision::Restart
}

pub(crate) fn replace_process(slot: &RefCell<WorkerProcess>, replacement: WorkerProcess) {
    let mut previous = slot.replace(replacement);
    if previous.child.try_wait().ok().flatten().is_none() {
        let _ = previous.child.kill();
    }
    let _ = previous.child.wait();
}

#[cfg(feature = "screen-translation")]
fn terminate_child_bounded(child: &mut Child, grace_period: Duration) -> std::io::Result<bool> {
    let deadline = Instant::now() + grace_period;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    match child.kill() {
        Ok(()) => {}
        Err(_error) if child.try_wait()?.is_some() => return Ok(false),
        Err(error) => return Err(error),
    }
    let _ = child.wait()?;
    Ok(true)
}

#[cfg(feature = "screen-translation")]
fn replace_optional_process(slot: &RefCell<Option<WorkerProcess>>, replacement: WorkerProcess) {
    if let Some(mut previous) = slot.replace(Some(replacement)) {
        if previous.child.try_wait().ok().flatten().is_none() {
            let _ = previous.child.kill();
        }
        let _ = previous.child.wait();
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shutdown();
        let mut children = vec![
            &mut self.input_child.get_mut().child,
            &mut self.speech_child.get_mut().child,
            &mut self.translation_child.get_mut().child,
        ];
        #[cfg(feature = "screen-translation")]
        if let Some(process) = self.ocr_child.get_mut().as_mut() {
            children.push(&mut process.child);
        }
        finish_worker_children(&mut children, Duration::from_secs(3));
    }
}

fn finish_worker_children(children: &mut [&mut Child], grace_period: Duration) {
    // All workers received Shutdown before this starts. One shared deadline
    // lets a history writer finish without multiplying the timeout by workers.
    let deadline = Instant::now() + grace_period;
    loop {
        let mut all_exited = true;
        for child in children.iter_mut() {
            if child.try_wait().ok().flatten().is_none() {
                all_exited = false;
            }
        }
        if all_exited {
            return;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    for child in children {
        if child.try_wait().ok().flatten().is_some() {
            continue;
        }
        match child.kill() {
            Ok(()) => {
                if let Err(error) = child.wait() {
                    rust_app_core::diagnostics::log_line(&format!(
                        "worker pid={} shutdown=reap_failed error={error}",
                        child.id()
                    ));
                }
            }
            Err(error) => {
                // A process may exit between try_wait and kill. Reap that
                // race, but never block indefinitely if termination failed.
                if child.try_wait().ok().flatten().is_none() {
                    rust_app_core::diagnostics::log_line(&format!(
                        "worker pid={} shutdown=kill_failed error={error}",
                        child.id()
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "worker_shutdown_regression_tests.rs"]
mod worker_shutdown_regression_tests;

pub(crate) fn spawn_initial_workers(
    startup_gate: &StartupSessionGate,
    speech_preference: SpeechBackendPreference,
) -> Result<Option<InitialWorkers>, Box<dyn Error>> {
    if !startup_gate.wait_until_worker_start_is_allowed() {
        return Ok(None);
    }
    let job = rust_platform_windows::WorkerJob::new()?;

    let Some((input_child, input)) = spawn_initial_worker(
        &job,
        startup_gate,
        WorkerKind::Input,
        INPUT_WORKER_EXE,
        RuntimeEvent::input,
    )?
    else {
        return Ok(None);
    };
    let speech_backends = speech_backend_plan(speech_preference)?;
    let Some((speech_child, speech)) = guarded_initial_spawn(
        startup_gate,
        || spawn_speech_worker(&job, speech_backends.active()),
        rust_platform_windows::session_is_ending,
        || {
            rust_app_core::diagnostics::log_line(
                "worker=SayFlex.Speech initial_spawn=retry_after_session_end_cancelled",
            );
        },
    )?
    else {
        return Ok(None);
    };
    let Some((translation_child, translation)) = spawn_initial_worker(
        &job,
        startup_gate,
        WorkerKind::Translation,
        TRANSLATION_WORKER_EXE,
        RuntimeEvent::translation,
    )?
    else {
        return Ok(None);
    };
    if !startup_gate.wait_until_worker_start_is_allowed() {
        return Ok(None);
    }
    Ok(Some(InitialWorkers {
        job,
        input_child,
        input,
        speech_child,
        speech,
        speech_backends,
        translation_child,
        translation,
    }))
}

pub(crate) fn spawn_initial_worker<T>(
    worker_job: &rust_platform_windows::WorkerJob,
    startup_gate: &StartupSessionGate,
    kind: WorkerKind,
    executable: &str,
    wrap: fn(u64, T) -> RuntimeEvent,
) -> Result<Option<(WorkerProcess, JsonWriter)>, Box<dyn Error>>
where
    T: DeserializeOwned + Send + 'static,
{
    guarded_initial_spawn(
        startup_gate,
        || spawn_worker(worker_job, kind, executable, wrap),
        rust_platform_windows::session_is_ending,
        || {
            rust_app_core::diagnostics::log_line(&format!(
                "worker={executable} initial_spawn=retry_after_session_end_cancelled"
            ));
        },
    )
}

pub(crate) fn guarded_initial_spawn<T, E>(
    startup_gate: &StartupSessionGate,
    mut spawn: impl FnMut() -> Result<T, E>,
    session_is_ending: impl Fn() -> bool,
    mut on_cancelled_retry: impl FnMut(),
) -> Result<Option<T>, E> {
    loop {
        if !startup_gate.wait_until_worker_start_is_allowed() {
            return Ok(None);
        }
        match spawn() {
            Ok(worker) => {
                if startup_gate.wait_until_worker_start_is_allowed() {
                    return Ok(Some(worker));
                }
                return Ok(None);
            }
            Err(_error) if session_is_ending() => {
                if !startup_gate.wait_until_worker_start_is_allowed() {
                    return Ok(None);
                }
                on_cancelled_retry();
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn spawn_worker<T>(
    worker_job: &rust_platform_windows::WorkerJob,
    kind: WorkerKind,
    executable: &str,
    wrap: fn(u64, T) -> RuntimeEvent,
) -> Result<(WorkerProcess, JsonWriter), Box<dyn Error>>
where
    T: DeserializeOwned + Send + 'static,
{
    let path = worker_path(executable)?;
    spawn_worker_at(
        worker_job,
        kind,
        executable,
        path,
        None,
        move |instance_id, event| Some(wrap(instance_id, event)),
    )
}

pub(crate) fn spawn_speech_worker(
    worker_job: &rust_platform_windows::WorkerJob,
    backend: SpeechBackend,
) -> Result<(WorkerProcess, JsonWriter), Box<dyn Error>> {
    let path = speech_worker_path(backend)?;
    let runtime_directory = (backend == SpeechBackend::Cuda)
        .then(trusted_cuda_runtime_directory)
        .flatten();
    if backend == SpeechBackend::Cuda && runtime_directory.is_none() {
        return Err("the CUDA worker is missing its verified runtime".into());
    }
    spawn_worker_at(
        worker_job,
        WorkerKind::Speech,
        SPEECH_WORKER_EXE,
        path,
        runtime_directory,
        |instance_id, event| match event {
            // Visualizer frames never enter the UI queue as individual
            // events; only the newest one is kept.
            SpeechWorkerEvent::AudioLevel {
                session_id,
                peak,
                spectrum,
            } => record_audio_level(AudioLevelFrame {
                instance_id,
                session_id,
                peak,
                spectrum,
            }),
            event => Some(RuntimeEvent::Speech { instance_id, event }),
        },
    )
}

#[cfg(feature = "screen-translation")]
pub(crate) fn spawn_ocr_worker(
    worker_job: &rust_platform_windows::WorkerJob,
) -> Result<(WorkerProcess, JsonWriter), Box<dyn Error>> {
    let path = worker_path(OCR_WORKER_EXE)?;
    spawn_worker_at(
        worker_job,
        WorkerKind::Ocr,
        OCR_WORKER_EXE,
        path,
        None,
        |instance_id, event: OcrWorkerEvent| Some(RuntimeEvent::Ocr { instance_id, event }),
    )
}

pub(crate) fn spawn_worker_at<T, F>(
    worker_job: &rust_platform_windows::WorkerJob,
    kind: WorkerKind,
    executable: &str,
    path: PathBuf,
    runtime_directory: Option<PathBuf>,
    wrap: F,
) -> Result<(WorkerProcess, JsonWriter), Box<dyn Error>>
where
    T: DeserializeOwned + Send + 'static,
    F: Fn(u64, T) -> Option<RuntimeEvent> + Send + 'static,
{
    let started_at = Instant::now();
    let instance_id = NEXT_WORKER_INSTANCE.fetch_add(1, Ordering::Relaxed);
    let mut command = Command::new(&path);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(runtime_directory) = runtime_directory {
        // The CUDA executable imports cuBLAS before Rust main() can harden dynamic
        // DLL loading. Give that child only the validated application runtime
        // (or a trusted system toolkit fallback) instead of inheriting PATH.
        command.env("PATH", runtime_directory);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    if let Err(error) = worker_job.assign(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("could not contain {executable} in the worker job: {error}").into());
    }
    if let Err(error) = rust_platform_windows::watch_process_exit(&child, started_at, move |exit| {
        dispatch_runtime_event(RuntimeEvent::WorkerExited {
            kind,
            instance_id,
            exit,
        });
    }) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("could not supervise {executable}: {error}").into());
    }
    let stdin = child.stdin.take().ok_or("worker stdin is unavailable")?;
    let stdout = child.stdout.take().ok_or("worker stdout is unavailable")?;
    let stderr = child.stderr.take().ok_or("worker stderr is unavailable")?;

    let output_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(executable)
        .to_owned();
    std::thread::Builder::new()
        .name(format!("{executable}-events"))
        .spawn(move || {
            let mut stream_result = "closed".to_owned();
            for line in BufReader::new(stdout).lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        stream_result = format!("read_error:{error}");
                        break;
                    }
                };
                match serde_json::from_str::<T>(&line) {
                    Ok(event) => {
                        if let Some(event) = wrap(instance_id, event) {
                            dispatch_runtime_event(event);
                        }
                    }
                    Err(error) => {
                        dispatch_runtime_event(RuntimeEvent::WorkerError {
                            kind,
                            instance_id,
                            message: format!("{output_name} sent invalid data: {error}"),
                        });
                    }
                }
            }
            rust_app_core::diagnostics::log_line(&format!(
                "worker={output_name} instance={instance_id} event_stream={stream_result}"
            ));
        })?;

    let diagnostics_name = executable.to_owned();
    std::thread::Builder::new()
        .name(format!("{executable}-diagnostics"))
        .spawn(move || {
            for bytes in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                // The worker can emit native diagnostics in the system code page.
                // Keep draining the pipe even when one line is not valid UTF-8.
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim_end_matches('\r');
                if routine_native_worker_log(&diagnostics_name, line) {
                    continue;
                }
                rust_app_core::diagnostics::log_line(&format!("worker={diagnostics_name} {line}"));
                mirror_worker_stderr(&mut std::io::stderr().lock(), &diagnostics_name, line);
            }
        })?;

    Ok((
        WorkerProcess {
            child,
            instance_id,
            started_at,
            startup: matches!(kind, WorkerKind::Speech | WorkerKind::Translation)
                .then(WorkerStartup::default),
            speech_model_prepare: SpeechModelPrepareWatchdog::default(),
            translation_model_prepare: TranslationModelPrepareWatchdog::default(),
        },
        JsonWriter::start(stdin, executable)?,
    ))
}

fn mirror_worker_stderr(writer: &mut impl Write, diagnostics_name: &str, line: &str) {
    // A GUI launcher may close its inherited stderr while the worker is still running.
    let _ = writeln!(writer, "{diagnostics_name}: {line}");
}

#[cfg(test)]
mod worker_stderr_mirror_tests {
    use super::mirror_worker_stderr;
    use std::io::{self, Write};

    struct ClosedPipe {
        attempts: usize,
    }

    impl Write for ClosedPipe {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            self.attempts += 1;
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "closed launcher pipe",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn closed_stderr_does_not_abort_subsequent_worker_diagnostics() {
        let mut pipe = ClosedPipe { attempts: 0 };

        mirror_worker_stderr(&mut pipe, "SayFlex.Speech.exe", "loading model");
        mirror_worker_stderr(&mut pipe, "SayFlex.Speech.exe", "model ready");

        assert_eq!(pipe.attempts, 2);
    }

    #[test]
    fn available_stderr_keeps_worker_prefix_and_line_boundaries() {
        let mut output = Vec::new();

        mirror_worker_stderr(&mut output, "SayFlex.Speech.exe", "loading model");
        mirror_worker_stderr(&mut output, "SayFlex.Speech.exe", "model ready");

        assert_eq!(
            output,
            b"SayFlex.Speech.exe: loading model\nSayFlex.Speech.exe: model ready\n"
        );
    }
}

pub(crate) fn routine_native_worker_log(executable: &str, line: &str) -> bool {
    executable == SPEECH_WORKER_EXE
        && (line.starts_with("whisper_init_state:")
            || line.starts_with("whisper_backend_init_gpu:")
            || line.starts_with("whisper_full_with_state: auto-detected language:"))
}

pub(crate) fn worker_path(executable: &str) -> Result<PathBuf, Box<dyn Error>> {
    let current = env::current_exe()?;
    let parent = current
        .parent()
        .ok_or("desktop executable has no parent directory")?;
    let sibling = parent.join(executable);
    if sibling.exists() {
        return Ok(sibling);
    }
    let development = development_worker_name(executable).map(|name| parent.join(name));
    if let Some(development) = development.filter(|path| path.exists()) {
        return Ok(development);
    }

    Err(format!(
        "required worker is missing: {}. Build the whole workspace before launching the desktop.",
        sibling.display()
    )
    .into())
}

pub(crate) fn development_worker_name(executable: &str) -> Option<&'static str> {
    match executable {
        INPUT_WORKER_EXE => Some(DEV_INPUT_WORKER_EXE),
        TRANSLATION_WORKER_EXE => Some(DEV_TRANSLATION_WORKER_EXE),
        #[cfg(feature = "screen-translation")]
        OCR_WORKER_EXE => Some(DEV_OCR_WORKER_EXE),
        _ => None,
    }
}

pub(crate) fn speech_worker_path(backend: SpeechBackend) -> Result<PathBuf, Box<dyn Error>> {
    let parent = env::current_exe()?
        .parent()
        .ok_or("desktop executable has no parent directory")?
        .to_owned();
    let installed = parent.join(match backend {
        SpeechBackend::Cuda => SPEECH_CUDA_EXE,
        SpeechBackend::Vulkan => SPEECH_VULKAN_EXE,
        SpeechBackend::Cpu if rust_platform_windows::cpu_supports_avx2_level() => SPEECH_CPU_EXE,
        SpeechBackend::Cpu => SPEECH_CPU_COMPAT_EXE,
    });
    if installed.is_file() {
        return Ok(installed);
    }
    if backend == SpeechBackend::Cpu {
        let development = parent.join(DEV_SPEECH_WORKER_EXE);
        if development.is_file() {
            return Ok(development);
        }
    }
    Err(format!(
        "the {} speech worker is not installed at {}",
        backend.display_name(),
        installed.display()
    )
    .into())
}

pub(crate) fn available_speech_backends() -> Vec<SpeechBackend> {
    [
        SpeechBackend::Cuda,
        SpeechBackend::Vulkan,
        SpeechBackend::Cpu,
    ]
    .into_iter()
    .filter(|backend| {
        // The GPU workers also run ggml's AVX2 CPU code; an older processor
        // uses only the compatibility CPU worker.
        (*backend == SpeechBackend::Cpu || rust_platform_windows::cpu_supports_avx2_level())
            && speech_worker_path(*backend).is_ok()
            && (*backend != SpeechBackend::Cuda || trusted_cuda_runtime_directory().is_some())
    })
    .collect()
}

pub(crate) fn speech_backend_plan(
    preference: SpeechBackendPreference,
) -> Result<SpeechBackendPlan, String> {
    SpeechBackendPlan::new(preference, available_speech_backends())
}

pub(crate) fn trusted_cuda_runtime_directory() -> Option<PathBuf> {
    let managed = rust_model_manager::CudaRuntimeManager::new(
        rust_app_core::product::data_root().join("runtimes"),
    );
    if managed.is_installed() {
        return managed.runtime_path().canonicalize().ok();
    }
    // A fresh trial must exercise the opt-in download even on a developer's
    // machine with an existing Toolkit. No installer ships NVIDIA files, so
    // the only other source is a CUDA Toolkit the user installed themselves.
    if rust_app_core::product::is_test_build() {
        return None;
    }
    let program_files = env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())?;
    let mut roots = Vec::new();
    if let Some(path) = env::var_os("CUDA_PATH") {
        roots.push(PathBuf::from(path));
    }
    let mut versioned = env::vars_os()
        .filter(|(name, _)| name.to_string_lossy().starts_with("CUDA_PATH_V"))
        .map(|(_, path)| PathBuf::from(path))
        .collect::<Vec<_>>();
    versioned.sort_by(|left, right| right.cmp(left));
    roots.extend(versioned);

    let toolkit_root = program_files
        .join("NVIDIA GPU Computing Toolkit")
        .join("CUDA");
    if let Ok(entries) = fs::read_dir(toolkit_root) {
        let mut installed = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        installed.sort_by(|left, right| right.cmp(left));
        roots.extend(installed);
    }

    roots.into_iter().find_map(|root| {
        let trusted_root = root.canonicalize().ok()?;
        if !trusted_root.starts_with(&program_files) {
            return None;
        }
        let directory = trusted_root.join("bin").join("x64").canonicalize().ok()?;
        cuda_runtime_is_complete(&directory).then_some(directory)
    })
}

pub(crate) fn cuda_runtime_is_complete(directory: &std::path::Path) -> bool {
    ["cublas64_13.dll", "cublasLt64_13.dll", "cudart64_13.dll"]
        .iter()
        .all(|name| directory.join(name).is_file())
}

#[cfg(test)]
mod startup_session_gate_tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use rust_platform_windows::SessionEndEvent;

    use super::{StartupSessionGate, guarded_initial_spawn};

    #[test]
    fn confirmed_session_end_prevents_initial_worker_creation() {
        let gate = StartupSessionGate::new();
        gate.observe(SessionEndEvent::Confirmed);
        let spawn_count = AtomicUsize::new(0);

        let result = guarded_initial_spawn(
            &gate,
            || {
                spawn_count.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
            || true,
            || {},
        )
        .unwrap();

        assert!(result.is_none());
        assert_eq!(spawn_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn query_blocks_initial_worker_creation_until_shutdown_is_cancelled() {
        let gate = Arc::new(StartupSessionGate::new());
        gate.observe(SessionEndEvent::Query);
        let spawn_count = Arc::new(AtomicUsize::new(0));
        let (result_sender, result_receiver) = mpsc::sync_channel(1);
        let worker_gate = Arc::clone(&gate);
        let worker_spawn_count = Arc::clone(&spawn_count);
        let thread = thread::spawn(move || {
            let result = guarded_initial_spawn(
                &worker_gate,
                || {
                    worker_spawn_count.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, ()>(())
                },
                || true,
                || {},
            );
            let _ = result_sender.send(result);
        });

        assert!(
            result_receiver
                .recv_timeout(Duration::from_millis(50))
                .is_err()
        );
        assert_eq!(spawn_count.load(Ordering::Relaxed), 0);

        gate.observe(SessionEndEvent::Cancelled);
        assert_eq!(
            result_receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            Some(())
        );
        assert_eq!(spawn_count.load(Ordering::Relaxed), 1);
        thread.join().unwrap();
    }

    #[test]
    fn confirmation_during_spawn_discards_the_new_worker() {
        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let gate = Arc::new(StartupSessionGate::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        let (spawned_sender, spawned_receiver) = mpsc::sync_channel(1);
        let (release_sender, release_receiver) = mpsc::sync_channel(1);
        let worker_gate = Arc::clone(&gate);
        let worker_dropped = Arc::clone(&dropped);
        let thread = thread::spawn(move || {
            guarded_initial_spawn(
                &worker_gate,
                || {
                    let _ = spawned_sender.send(());
                    let _ = release_receiver.recv();
                    Ok::<_, ()>(DropProbe(Arc::clone(&worker_dropped)))
                },
                || true,
                || {},
            )
            .unwrap()
        });

        spawned_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        gate.observe(SessionEndEvent::Confirmed);
        let _ = release_sender.send(());

        assert!(thread.join().unwrap().is_none());
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn failed_spawn_during_query_retries_only_after_cancellation() {
        let gate = Arc::new(StartupSessionGate::new());
        let session_is_ending = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let retries = Arc::new(AtomicUsize::new(0));
        let (failed_sender, failed_receiver) = mpsc::sync_channel(1);
        let (ending_observed_sender, ending_observed_receiver) = mpsc::sync_channel(1);
        let worker_gate = Arc::clone(&gate);
        let worker_ending = Arc::clone(&session_is_ending);
        let worker_attempts = Arc::clone(&attempts);
        let worker_retries = Arc::clone(&retries);
        let thread = thread::spawn(move || {
            guarded_initial_spawn(
                &worker_gate,
                || {
                    let attempt = worker_attempts.fetch_add(1, Ordering::Relaxed);
                    if attempt == 0 {
                        worker_ending.store(true, Ordering::Release);
                        worker_gate.observe(SessionEndEvent::Query);
                        let _ = failed_sender.send(());
                        Err("loader unavailable")
                    } else {
                        Ok("worker")
                    }
                },
                || {
                    let ending = worker_ending.load(Ordering::Acquire);
                    if ending {
                        let _ = ending_observed_sender.send(());
                    }
                    ending
                },
                || {
                    worker_retries.fetch_add(1, Ordering::Relaxed);
                },
            )
        });

        failed_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        ending_observed_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        session_is_ending.store(false, Ordering::Release);
        // WM_ENDSESSION clears the process-wide flag before it publishes the
        // Cancelled event. Mirror that production ordering so the test cannot
        // make the retry observe a synthetic half-cancelled state.
        gate.observe(SessionEndEvent::Cancelled);

        assert_eq!(thread.join().unwrap().unwrap(), Some("worker"));
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert_eq!(retries.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod worker_lifecycle_tests {
    use std::time::{Duration, Instant};

    use rust_platform_windows::ProcessExit;

    use super::{
        RestartAttempt, RestartPolicyDecision, WORKER_STARTUP_DEADLINE, WorkerLifecycle,
        WorkerStartup, decide_worker_restart,
    };

    fn worker_exit(uptime: Duration) -> ProcessExit {
        ProcessExit {
            exit_code: Some(0xC000_0142),
            uptime,
        }
    }

    #[test]
    fn session_end_never_consumes_a_restart_attempt_or_spawns() {
        let mut attempts = Vec::new();
        let decision = decide_worker_restart(
            WorkerLifecycle::SessionEnding,
            true,
            worker_exit(Duration::from_millis(20)),
            None,
            &mut attempts,
            Instant::now(),
            None,
        );

        assert_eq!(decision, RestartPolicyDecision::Defer);
        assert!(attempts.is_empty());
    }

    #[test]
    fn confirmed_shutdown_never_restarts_a_worker() {
        let mut attempts = Vec::new();
        let decision = decide_worker_restart(
            WorkerLifecycle::Stopping,
            true,
            worker_exit(Duration::from_secs(30)),
            None,
            &mut attempts,
            Instant::now(),
            None,
        );

        assert_eq!(decision, RestartPolicyDecision::Stop);
        assert!(attempts.is_empty());
    }

    #[test]
    fn repeated_loader_failure_is_not_relaunched_forever() {
        let mut attempts = Vec::new();
        let now = Instant::now();
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(Duration::from_millis(25)),
                None,
                &mut attempts,
                now,
                None,
            ),
            RestartPolicyDecision::Restart
        );
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(Duration::from_millis(30)),
                None,
                &mut attempts,
                now + Duration::from_secs(1),
                None,
            ),
            RestartPolicyDecision::RejectRepeatedStartupFailure
        );
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn starting_again_does_not_extend_the_handshake_deadline() {
        let now = Instant::now();
        let mut startup = WorkerStartup::default();
        startup.begin(now);
        startup.begin(now + Duration::from_secs(1));

        assert!(startup.admit_event(false, now + Duration::from_secs(2)));
        assert!(!startup.is_expired(now + WORKER_STARTUP_DEADLINE - Duration::from_millis(1)));
        assert!(startup.is_expired(now + WORKER_STARTUP_DEADLINE));
        assert!(!startup.admit_event(true, now + WORKER_STARTUP_DEADLINE));
    }

    #[test]
    fn accepted_ready_disarms_the_deadline_permanently() {
        let now = Instant::now();
        let mut startup = WorkerStartup::default();
        startup.begin(now);

        assert!(startup.admit_event(false, now));
        assert!(startup.admit_event(true, now + Duration::from_secs(1)));

        startup.begin(now + Duration::from_secs(2));
        let later = now + WORKER_STARTUP_DEADLINE * 2;
        assert!(!startup.is_expired(later));
        assert!(startup.admit_event(false, later));
        assert!(startup.admit_event(true, later));
        assert_eq!(startup.ready_since(), Some(now + Duration::from_secs(1)));
    }

    #[test]
    fn speech_model_prepare_arms_only_for_native_work_and_clears_on_its_terminal() {
        use rust_protocol::SpeechWorkerEvent;

        use super::{SPEECH_MODEL_PREPARE_DEADLINE, SpeechModelPrepareWatchdog};

        let now = Instant::now();
        let deadline = now + SPEECH_MODEL_PREPARE_DEADLINE;
        let mut watch = SpeechModelPrepareWatchdog::default();
        watch.observe(
            &SpeechWorkerEvent::ModelInstalled {
                catalog_id: "selected".to_owned(),
                path: String::new(),
            },
            now,
        );
        assert!(!watch.is_expired(deadline));

        watch.observe(
            &SpeechWorkerEvent::ModelPrepareStarted {
                catalog_id: "selected".to_owned(),
            },
            now,
        );
        assert!(!watch.is_expired(deadline - Duration::from_millis(1)));
        assert!(watch.is_expired(deadline));
        for code in ["model_install", "model_busy"] {
            watch.observe(
                &SpeechWorkerEvent::Failed {
                    session_id: None,
                    code: code.to_owned(),
                    message: String::new(),
                    retryable: true,
                    attempts: Vec::new(),
                },
                deadline,
            );
        }
        assert!(watch.is_expired(deadline));

        for catalog_id in ["previous", "selected"] {
            watch.observe(
                &SpeechWorkerEvent::ModelReady {
                    catalog_id: catalog_id.to_owned(),
                    path: String::new(),
                    backend: "cpu".to_owned(),
                    load_duration_ms: 10,
                    warmup_duration_ms: 0,
                },
                deadline,
            );
            assert_eq!(watch.is_expired(deadline), catalog_id == "previous");
        }

        for code in ["model_prepare", "model_load"] {
            watch.observe(
                &SpeechWorkerEvent::ModelPrepareStarted {
                    catalog_id: "next".to_owned(),
                },
                deadline,
            );
            watch.observe(
                &SpeechWorkerEvent::Failed {
                    session_id: None,
                    code: code.to_owned(),
                    message: String::new(),
                    retryable: true,
                    attempts: Vec::new(),
                },
                deadline,
            );
            assert!(!watch.is_expired(deadline + SPEECH_MODEL_PREPARE_DEADLINE));
        }
    }

    #[test]
    fn a_closed_instance_cannot_resume_sending_events() {
        let now = Instant::now();
        let mut startup = WorkerStartup::default();
        startup.begin(now);
        startup.close();

        assert!(!startup.admit_event(true, now));
        assert!(!startup.admit_event(false, now));
        assert!(!startup.is_expired(now + WORKER_STARTUP_DEADLINE));
    }

    #[test]
    fn repeated_unready_exit_exhausts_retry_even_outside_the_rolling_window() {
        let now = Instant::now();
        let mut attempts = Vec::new();
        let mut startup = WorkerStartup::default();
        startup.begin(now);
        startup.close();
        let uptime = WORKER_STARTUP_DEADLINE;
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(uptime),
                Some(startup),
                &mut attempts,
                now + uptime,
                None,
            ),
            RestartPolicyDecision::Restart
        );

        let mut retry = WorkerStartup::default();
        retry.inherit_retry(Some(startup));
        retry.begin(now + uptime);
        retry.close();
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(uptime),
                Some(retry),
                &mut attempts,
                now + uptime * 2,
                None,
            ),
            RestartPolicyDecision::RejectRepeatedHandshakeFailure
        );
    }

    #[test]
    fn a_successful_retry_can_restart_after_a_later_unrelated_exit() {
        let now = Instant::now();
        let mut attempts = Vec::new();
        let mut startup = WorkerStartup::default();
        startup.begin(now);

        let mut retry = WorkerStartup::default();
        retry.inherit_retry(Some(startup));
        retry.begin(now + WORKER_STARTUP_DEADLINE);
        assert!(retry.admit_event(true, now + WORKER_STARTUP_DEADLINE + Duration::from_secs(1)));
        retry.close();
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(WORKER_STARTUP_DEADLINE),
                Some(retry),
                &mut attempts,
                now + WORKER_STARTUP_DEADLINE * 2,
                None,
            ),
            RestartPolicyDecision::Restart
        );
    }

    fn ready_startup(started_at: Instant, ready_after: Duration) -> WorkerStartup {
        let mut startup = WorkerStartup::default();
        startup.begin(started_at);
        assert!(startup.admit_event(true, started_at + ready_after));
        startup.close();
        startup
    }

    #[test]
    fn spaced_ready_speech_exits_spend_the_same_backend_budget() {
        let mut started_at = Instant::now();
        let mut attempts = Vec::new();
        let uptime = Duration::from_secs(30);
        for expected in [
            RestartPolicyDecision::Restart,
            RestartPolicyDecision::Restart,
            RestartPolicyDecision::Restart,
            RestartPolicyDecision::RejectRateLimit,
        ] {
            let startup = ready_startup(started_at, Duration::from_secs(1));
            assert_eq!(
                decide_worker_restart(
                    WorkerLifecycle::Running,
                    true,
                    worker_exit(uptime),
                    Some(startup),
                    &mut attempts,
                    started_at + uptime,
                    Some(started_at),
                ),
                expected,
            );
            started_at += uptime;
        }
    }

    #[test]
    fn only_a_full_window_after_ready_resets_the_speech_budget() {
        let now = Instant::now();
        let mut attempts = vec![
            RestartAttempt {
                at: now,
                startup_failure: false,
            };
            3
        ];
        let started_at = now + Duration::from_secs(1);
        let uptime = Duration::from_secs(90);
        let startup = ready_startup(started_at, Duration::from_secs(31));
        let noticed_at = started_at + uptime + Duration::from_secs(120);
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::SessionEnding,
                true,
                worker_exit(uptime),
                Some(startup),
                &mut attempts,
                noticed_at,
                Some(started_at),
            ),
            RestartPolicyDecision::Defer
        );
        assert_eq!(attempts.len(), 3);
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(uptime),
                Some(startup),
                &mut attempts,
                noticed_at,
                Some(started_at),
            ),
            RestartPolicyDecision::RejectRateLimit
        );

        let healthy_startup = ready_startup(noticed_at, Duration::from_secs(30));
        assert_eq!(
            decide_worker_restart(
                WorkerLifecycle::Running,
                true,
                worker_exit(uptime),
                Some(healthy_startup),
                &mut attempts,
                noticed_at + uptime,
                Some(noticed_at),
            ),
            RestartPolicyDecision::Restart
        );
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn stale_exit_from_replaced_process_is_ignored() {
        let mut attempts = vec![RestartAttempt {
            at: Instant::now(),
            startup_failure: false,
        }];
        let decision = decide_worker_restart(
            WorkerLifecycle::Running,
            false,
            worker_exit(Duration::from_secs(30)),
            None,
            &mut attempts,
            Instant::now(),
            None,
        );

        assert_eq!(decision, RestartPolicyDecision::Stale);
        assert_eq!(attempts.len(), 1);
    }
}

#[cfg(test)]
mod translation_model_prepare_tests {
    use super::{
        TRANSLATION_MODEL_PREPARE_DEADLINE, TranslationModelPrepareState,
        TranslationModelPrepareWatchdog,
    };
    use rust_protocol::{PROTOCOL_VERSION, TranslationWorkerEvent};
    use std::time::{Duration, Instant};

    fn start(operation_id: u64) -> TranslationWorkerEvent {
        TranslationWorkerEvent::ModelPreparationStarted { operation_id }
    }

    fn finish(operation_id: u64) -> TranslationWorkerEvent {
        TranslationWorkerEvent::ModelPreparationFinished { operation_id }
    }

    fn progress(
        preparation_id: Option<u64>,
        downloaded_bytes: u64,
        total_bytes: u64,
    ) -> TranslationWorkerEvent {
        TranslationWorkerEvent::ModelDownloadProgress {
            preparation_id,
            catalog_id: "text-model".to_owned(),
            downloaded_bytes,
            total_bytes,
        }
    }

    fn ready(protocol_version: u32) -> TranslationWorkerEvent {
        TranslationWorkerEvent::Ready {
            protocol_version,
            selected_catalog_id: None,
            selected_tier: None,
            models: Vec::new(),
        }
    }

    #[test]
    fn translation_prepare_needs_new_positive_correlated_bytes() {
        let now = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        assert!(!watch.is_expired(now + TRANSLATION_MODEL_PREPARE_DEADLINE));
        watch.observe(&start(7), now);
        let advance = now + Duration::from_secs(30);
        assert!(watch.observe(&progress(Some(7), 12, 100), advance));
        assert!(!watch.is_expired(now + TRANSLATION_MODEL_PREPARE_DEADLINE));

        let original_deadline = advance + TRANSLATION_MODEL_PREPARE_DEADLINE;
        for event in [
            progress(None, 90, 100),
            progress(Some(6), 91, 100),
            progress(Some(8), 92, 100),
            progress(Some(7), 12, 100),
            progress(Some(7), 10, 100),
            progress(Some(7), 0, 200),
        ] {
            assert!(!watch.observe(&event, original_deadline - Duration::from_secs(1)));
            assert!(watch.is_expired(original_deadline));
        }
    }

    #[test]
    fn translation_prepare_keeps_the_highest_progress_of_each_download() {
        let now = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        watch.observe(&progress(Some(7), 90, 100), now + Duration::from_secs(10));
        let next_download = now + TRANSLATION_MODEL_PREPARE_DEADLINE;
        watch.observe(&progress(Some(7), 1, 200), next_download);
        let deadline = next_download + TRANSLATION_MODEL_PREPARE_DEADLINE;
        assert!(!watch.is_expired(deadline - Duration::from_secs(1)));
        watch.observe(
            &progress(Some(7), 88, 100),
            deadline - Duration::from_secs(1),
        );
        assert!(watch.is_expired(deadline));
    }

    #[test]
    fn translation_prepare_renews_on_the_first_compatible_ready_only() {
        let now = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        watch.observe(&ready(PROTOCOL_VERSION + 1), now + Duration::from_secs(10));
        let inventory_finished = now + Duration::from_secs(100);
        watch.observe(&ready(PROTOCOL_VERSION), inventory_finished);
        let deadline = inventory_finished + TRANSLATION_MODEL_PREPARE_DEADLINE;
        assert!(!watch.is_expired(deadline - Duration::from_secs(1)));
        watch.observe(&ready(PROTOCOL_VERSION), deadline - Duration::from_secs(1));
        assert!(watch.is_expired(deadline));
    }

    #[test]
    fn translation_prepare_completes_only_the_current_operation() {
        let now = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        let replacement = now + Duration::from_secs(10);
        watch.observe(&start(8), replacement);
        watch.observe(&finish(7), replacement + Duration::from_secs(1));
        let terminal = replacement + Duration::from_secs(2);
        watch.observe(&start(7), terminal);
        assert!(watch.is_expired(replacement + TRANSLATION_MODEL_PREPARE_DEADLINE));

        watch.observe(&finish(8), terminal);
        watch.observe(&start(8), terminal);
        assert!(!watch.is_expired(terminal + TRANSLATION_MODEL_PREPARE_DEADLINE));

        watch.observe(&start(9), terminal);
        assert!(watch.is_expired(terminal + TRANSLATION_MODEL_PREPARE_DEADLINE));
    }

    #[test]
    fn late_progress_does_not_extend_but_matching_finish_disarms_an_expired_operation() {
        let now = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        let deadline = now + TRANSLATION_MODEL_PREPARE_DEADLINE;
        watch.observe(&progress(Some(7), 1, 100), deadline);
        watch.observe(&ready(PROTOCOL_VERSION), deadline);
        watch.observe(&start(8), deadline);
        assert!(watch.is_expired(deadline));
        watch.observe(&finish(7), deadline);
        assert!(!watch.is_expired(deadline));

        watch.observe(&start(8), deadline);
        assert!(watch.is_expired(deadline + TRANSLATION_MODEL_PREPARE_DEADLINE));

        watch.state = TranslationModelPrepareState::TimedOut;
        watch.observe(&finish(8), deadline);
        watch.observe(&start(9), deadline);
        assert!(!watch.is_expired(deadline + TRANSLATION_MODEL_PREPARE_DEADLINE));
        assert!(matches!(
            watch.state,
            TranslationModelPrepareState::TimedOut
        ));
    }

    #[test]
    fn a_finished_download_has_time_to_be_read_from_a_slow_disk() {
        let now = Instant::now();
        let limit = now + TRANSLATION_MODEL_PREPARE_DEADLINE;
        let bytes = 19_502_694_048;
        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        watch.observe(&progress(Some(7), bytes - 1, bytes), now);
        assert!(watch.is_expired(limit));

        let mut watch = TranslationModelPrepareWatchdog::default();
        watch.observe(&start(7), now);
        watch.observe(&progress(Some(7), bytes, bytes), now);
        assert!(!watch.is_expired(limit + Duration::from_secs(389)));
        assert!(watch.is_expired(limit + Duration::from_secs(390)));
    }

    #[test]
    fn a_request_blocked_by_model_preparation_has_time_to_finish_afterward() {
        let started = Instant::now();
        let mut watch = TranslationModelPrepareWatchdog::default();
        assert!(!watch.blocks_request_watchdog(started));
        watch.observe(&start(7), started);
        let finished = started + crate::TRANSLATION_DEADLINE;
        assert!(watch.blocks_request_watchdog(finished));
        watch.observe(&finish(7), finished);
        assert!(watch.blocks_request_watchdog(finished));
        assert!(!watch.blocks_request_watchdog(finished + crate::TRANSLATION_DEADLINE));
    }
}

#[cfg(all(test, feature = "screen-translation"))]
mod ocr_supervision_tests {
    use std::{process::Command, time::Duration};

    use rust_protocol::RequestId;

    use super::{
        DEV_OCR_WORKER_EXE, OCR_WORKER_EXE, OcrRequestOwner, OcrRequestState,
        development_worker_name, ocr_watchdog_is_current, terminate_child_bounded,
    };

    #[test]
    fn installed_ocr_worker_has_an_explicit_development_sibling() {
        assert_eq!(
            development_worker_name(OCR_WORKER_EXE),
            Some(DEV_OCR_WORKER_EXE)
        );
    }

    #[test]
    fn stale_ocr_watchdogs_cannot_terminate_a_new_request_or_worker() {
        let active = RequestId::new();
        let stale = RequestId::new();
        assert!(ocr_watchdog_is_current(Some(active), 7, active, 7));
        assert!(!ocr_watchdog_is_current(Some(active), 7, stale, 7));
        assert!(!ocr_watchdog_is_current(Some(active), 7, active, 6));
        assert!(!ocr_watchdog_is_current(None, 7, active, 7));
    }

    #[test]
    fn cancellation_keeps_the_ocr_watchdog_owned_until_a_terminal_event() {
        let request_id = RequestId::new();
        let stale = RequestId::new();
        let mut owner = OcrRequestOwner::default();

        owner.start(request_id, 7);
        assert_eq!(owner.state(), OcrRequestState::Running);
        assert!(owner.request_cancel(request_id));
        assert_eq!(owner.state(), OcrRequestState::CancelRequested);
        assert!(owner.watchdog_is_current(request_id, 7));
        assert!(!owner.terminate(stale, 7));
        assert!(owner.watchdog_is_current(request_id, 7));
        assert!(owner.terminate(request_id, 7));
        assert_eq!(owner.state(), OcrRequestState::Terminated);
        assert!(!owner.watchdog_is_current(request_id, 7));
    }

    #[test]
    fn bounded_worker_stop_kills_and_reaps_a_process_that_ignores_the_grace_period() {
        use std::os::windows::process::CommandExt;

        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .creation_flags(super::CREATE_NO_WINDOW);
        let mut child = command.spawn().unwrap();

        let forced = terminate_child_bounded(&mut child, Duration::from_millis(20)).unwrap();

        assert!(forced);
        assert!(child.try_wait().unwrap().is_some());
    }
}
