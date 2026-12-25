use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Result, anyhow};
use rust_protocol::{
    RequestId, TranslationFailureKind, TranslationFailureReport, TranslationProviderEntry,
    TranslationProviderStatus, TranslationWorkerEvent,
};
use rust_translation_engine::TranslationCancelled;

use crate::{
    Asked, EventWriter, WorkerState,
    providers::{Providers, ProvidersSnapshot},
    recover_lock, translate_request,
};

struct Job {
    state: Arc<Mutex<WorkerState>>,
    providers: Option<ProvidersSnapshot>,
    writer: EventWriter,
    asked: Asked,
    generation: u64,
}

struct QueueState<T> {
    pending: Option<T>,
    shutdown: bool,
    #[cfg(test)]
    blocker: Option<(SyncSender<()>, Receiver<()>)>,
}

impl<T> Default for QueueState<T> {
    fn default() -> Self {
        Self {
            pending: None,
            shutdown: false,
            #[cfg(test)]
            blocker: None,
        }
    }
}

impl<T> QueueState<T> {
    fn replace_pending(&mut self, job: T) -> Option<T> {
        self.pending.replace(job)
    }

    fn take_pending(&mut self) -> Option<T> {
        self.pending.take()
    }
}

enum ProviderCommand {
    Translate {
        state: Arc<Mutex<WorkerState>>,
        writer: EventWriter,
        asked: Asked,
        generation: u64,
    },
    Cancel(RequestId),
    CancelAll,
    SetEntries {
        entries: Vec<TranslationProviderEntry>,
        reply: SyncSender<Vec<TranslationProviderStatus>>,
    },
    SetCredential {
        provider_id: String,
        secret: Option<String>,
        reply: SyncSender<(Result<(), String>, Vec<TranslationProviderStatus>)>,
    },
    Statuses {
        reply: SyncSender<(Option<String>, Vec<TranslationProviderStatus>)>,
    },
    Adopt(ProvidersSnapshot),
    #[cfg(test)]
    BlockNetwork {
        entered: SyncSender<()>,
        release: Receiver<()>,
    },
    Shutdown,
}

/// Owns every mutable part of the provider configuration on one control actor.
/// A second, fixed thread executes at most one immutable request snapshot at a
/// time. Consequently credential/status commands never wait for network I/O,
/// no request creates an OS thread, and user work remains bounded to one active
/// request plus one replaceable pending request.
///
/// Rewriting a dictation has a lane of its own: neither it nor a translation
/// may end the other one unseen. So has the list of models for its settings.
pub(crate) struct ProviderActorHandle {
    rewrites: RewriteLane,
    model_lists: RewriteLane,
    generation: Arc<AtomicU64>,
    current_request: Arc<Mutex<Option<RequestId>>>,
    commands: SyncSender<ProviderCommand>,
    actor_thread: Option<JoinHandle<()>>,
    network_thread: Option<JoinHandle<()>>,
    actor_finished: Receiver<()>,
    network_finished: Receiver<()>,
}

/// One rewrite runs, one waits. The model itself is shared: whoever holds the
/// worker state uses it.
struct RewriteLane {
    generation: Arc<AtomicU64>,
    current_request: Arc<Mutex<Option<RequestId>>>,
    queue: Arc<(Mutex<QueueState<Job>>, Condvar)>,
    thread: Option<JoinHandle<()>>,
    finished: Receiver<()>,
}

impl RewriteLane {
    fn start(name: &str, commands: SyncSender<ProviderCommand>) -> Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let current_request = Arc::new(Mutex::new(None));
        let queue = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let (finished_sender, finished) = mpsc::sync_channel(1);
        let (worker_queue, worker_generation, worker_current) = (
            Arc::clone(&queue),
            Arc::clone(&generation),
            Arc::clone(&current_request),
        );
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                worker_loop(worker_queue, worker_generation, worker_current, commands);
                let _ = finished_sender.send(());
            })?;
        Ok(Self {
            generation,
            current_request,
            queue,
            thread: Some(thread),
            finished,
        })
    }

    fn submit(&self, state: Arc<Mutex<WorkerState>>, writer: EventWriter, asked: Asked) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *recover_lock(&self.current_request) = Some(asked.request_id());
        let (lock, wake) = &*self.queue;
        let replaced = recover_lock(lock).replace_pending(Job {
            state,
            providers: None,
            writer,
            asked,
            generation,
        });
        wake.notify_one();
        if let Some(job) = replaced {
            job.report_cancelled();
        }
    }

    fn cancel(&self, request_id: RequestId) {
        if *recover_lock(&self.current_request) == Some(request_id) {
            self.cancel_all();
        }
    }

    fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let pending = recover_lock(&self.queue.0).take_pending();
        if let Some(job) = pending {
            job.report_cancelled();
        }
    }

    fn begin_shutdown(&self) {
        self.cancel_all();
        recover_lock(&self.queue.0).shutdown = true;
        self.queue.1.notify_one();
    }
}

impl Job {
    fn report_cancelled(&self) {
        let _ = self.writer.send(&TranslationWorkerEvent::Cancelled {
            request_id: self.asked.request_id(),
        });
    }
}

impl ProviderActorHandle {
    pub(crate) fn start(providers: Providers) -> Result<Self> {
        let generation = Arc::new(AtomicU64::new(0));
        let current_request = Arc::new(Mutex::new(None));
        let queue = Arc::new((Mutex::new(QueueState::default()), Condvar::new()));
        let (commands, command_receiver) = mpsc::sync_channel(64);
        let (actor_finished_sender, actor_finished) = mpsc::sync_channel(1);
        let (network_finished_sender, network_finished) = mpsc::sync_channel(1);

        let actor_queue = Arc::clone(&queue);
        let actor_thread = thread::Builder::new()
            .name("translation-provider-control".to_owned())
            .spawn(move || {
                control_loop(providers, command_receiver, actor_queue);
                let _ = actor_finished_sender.send(());
            })?;

        let worker_generation = Arc::clone(&generation);
        let worker_current = Arc::clone(&current_request);
        let worker_queue = Arc::clone(&queue);
        let worker_commands = commands.clone();
        let network_thread = thread::Builder::new()
            .name("translation-provider-network".to_owned())
            .spawn(move || {
                worker_loop(
                    worker_queue,
                    worker_generation,
                    worker_current,
                    worker_commands,
                );
                let _ = network_finished_sender.send(());
            })?;

        Ok(Self {
            rewrites: RewriteLane::start("rewrite", commands.clone())?,
            model_lists: RewriteLane::start("rewrite-models", commands.clone())?,
            generation,
            current_request,
            commands,
            actor_thread: Some(actor_thread),
            network_thread: Some(network_thread),
            actor_finished,
            network_finished,
        })
    }

    pub(crate) fn submit(
        &self,
        state: Arc<Mutex<WorkerState>>,
        writer: EventWriter,
        asked: Asked,
    ) -> Result<()> {
        match asked {
            Asked::Rewrite { .. } => {
                self.rewrites.submit(state, writer, asked);
                return Ok(());
            }
            Asked::RewriteModels { .. } => {
                self.model_lists.submit(state, writer, asked);
                return Ok(());
            }
            _ => {}
        }
        let request_id = asked.request_id();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *recover_lock(&self.current_request) = Some(request_id);
        self.commands
            .send(ProviderCommand::Translate {
                state,
                writer,
                asked,
                generation,
            })
            .map_err(|_| anyhow!("translation provider actor is shutting down"))
    }

    pub(crate) fn set_entries(
        &self,
        entries: &[TranslationProviderEntry],
    ) -> Vec<TranslationProviderStatus> {
        let (reply, answer) = mpsc::sync_channel(1);
        if self
            .commands
            .send(ProviderCommand::SetEntries {
                entries: entries.to_vec(),
                reply,
            })
            .is_err()
        {
            return Vec::new();
        }
        answer.recv().unwrap_or_default()
    }

    pub(crate) fn set_credential(
        &self,
        provider_id: &str,
        secret: Option<&str>,
    ) -> (Result<(), String>, Vec<TranslationProviderStatus>) {
        let (reply, answer) = mpsc::sync_channel(1);
        if self
            .commands
            .send(ProviderCommand::SetCredential {
                provider_id: provider_id.to_owned(),
                secret: secret.map(str::to_owned),
                reply,
            })
            .is_err()
        {
            return (
                Err("translation provider actor is shutting down".to_owned()),
                Vec::new(),
            );
        }
        answer.recv().unwrap_or_else(|_| {
            (
                Err("translation provider actor did not answer".to_owned()),
                Vec::new(),
            )
        })
    }

    pub(crate) fn statuses(&self) -> (Option<String>, Vec<TranslationProviderStatus>) {
        let (reply, answer) = mpsc::sync_channel(1);
        if self
            .commands
            .send(ProviderCommand::Statuses { reply })
            .is_err()
        {
            return (
                Some("translation provider actor is shutting down".to_owned()),
                Vec::new(),
            );
        }
        answer.recv().unwrap_or_else(|_| {
            (
                Some("translation provider actor did not answer".to_owned()),
                Vec::new(),
            )
        })
    }

    pub(crate) fn cancel(&self, request_id: RequestId) {
        self.rewrites.cancel(request_id);
        if *recover_lock(&self.current_request) != Some(request_id) {
            return;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        let _ = self.commands.send(ProviderCommand::Cancel(request_id));
    }

    pub(crate) fn cancel_all(&self) {
        self.rewrites.cancel_all();
        self.generation.fetch_add(1, Ordering::AcqRel);
        let _ = self.commands.send(ProviderCommand::CancelAll);
    }

    /// Requests shutdown and waits only for a short cooperative window. A
    /// blocking HTTP call cannot be interrupted safely by std/reqwest; if it
    /// does not return, dropping its JoinHandle deliberately detaches it and
    /// process teardown terminates it instead of hanging shutdown.
    pub(crate) fn shutdown(mut self) -> bool {
        self.rewrites.begin_shutdown();
        self.model_lists.begin_shutdown();
        self.generation.fetch_add(1, Ordering::AcqRel);
        let _ = self.commands.send(ProviderCommand::Shutdown);
        let actor_stopped = join_with_deadline(
            self.actor_thread.take(),
            &self.actor_finished,
            Duration::from_millis(250),
        );
        let network_stopped = join_with_deadline(
            self.network_thread.take(),
            &self.network_finished,
            Duration::from_millis(250),
        );
        let rewrites_stopped = join_with_deadline(
            self.rewrites.thread.take(),
            &self.rewrites.finished,
            Duration::from_millis(250),
        );
        let model_lists_stopped = join_with_deadline(
            self.model_lists.thread.take(),
            &self.model_lists.finished,
            Duration::from_millis(250),
        );
        actor_stopped && network_stopped && rewrites_stopped && model_lists_stopped
    }
}

fn control_loop(
    mut providers: Providers,
    commands: Receiver<ProviderCommand>,
    queue: Arc<(Mutex<QueueState<Job>>, Condvar)>,
) {
    while let Ok(command) = commands.recv() {
        match command {
            ProviderCommand::Translate {
                state,
                writer,
                asked,
                generation,
            } => {
                let provider_snapshot = providers.routing_required().then(|| providers.snapshot());
                let (lock, wake) = &*queue;
                let mut queue = recover_lock(lock);
                if queue.shutdown {
                    let _ = writer.send(&TranslationWorkerEvent::Cancelled {
                        request_id: asked.request_id(),
                    });
                    continue;
                }
                if let Some(replaced) = queue.replace_pending(Job {
                    state,
                    providers: provider_snapshot,
                    writer: writer.clone(),
                    asked,
                    generation,
                }) {
                    let _ = replaced.writer.send(&TranslationWorkerEvent::Cancelled {
                        request_id: replaced.asked.request_id(),
                    });
                }
                wake.notify_one();
            }
            ProviderCommand::Cancel(request_id) => {
                let (lock, _) = &*queue;
                let mut queue = recover_lock(lock);
                if queue
                    .pending
                    .as_ref()
                    .is_some_and(|job| job.asked.request_id() == request_id)
                    && let Some(job) = queue.take_pending()
                {
                    let _ = job
                        .writer
                        .send(&TranslationWorkerEvent::Cancelled { request_id });
                }
            }
            ProviderCommand::CancelAll => {
                let (lock, _) = &*queue;
                if let Some(job) = recover_lock(lock).take_pending() {
                    let _ = job.writer.send(&TranslationWorkerEvent::Cancelled {
                        request_id: job.asked.request_id(),
                    });
                }
            }
            ProviderCommand::SetEntries { entries, reply } => {
                providers.set_entries(&entries);
                let _ = reply.send(providers.statuses());
            }
            ProviderCommand::SetCredential {
                provider_id,
                secret,
                reply,
            } => {
                let outcome = providers.set_credential(&provider_id, secret.as_deref());
                let statuses = providers.statuses();
                let _ = reply.send((outcome, statuses));
            }
            ProviderCommand::Statuses { reply } => {
                let recovery = providers.recovery_message();
                let _ = reply.send((recovery, providers.statuses()));
            }
            ProviderCommand::Adopt(snapshot) => providers.adopt(snapshot),
            #[cfg(test)]
            ProviderCommand::BlockNetwork { entered, release } => {
                let (lock, wake) = &*queue;
                recover_lock(lock).blocker = Some((entered, release));
                wake.notify_one();
            }
            ProviderCommand::Shutdown => {
                let (lock, wake) = &*queue;
                let mut queue = recover_lock(lock);
                queue.shutdown = true;
                if let Some(job) = queue.take_pending() {
                    let _ = job.writer.send(&TranslationWorkerEvent::Cancelled {
                        request_id: job.asked.request_id(),
                    });
                }
                wake.notify_one();
                return;
            }
        }
    }
}

fn worker_loop(
    queue: Arc<(Mutex<QueueState<Job>>, Condvar)>,
    generation: Arc<AtomicU64>,
    current_request: Arc<Mutex<Option<RequestId>>>,
    commands: SyncSender<ProviderCommand>,
) {
    loop {
        let job = {
            let (lock, wake) = &*queue;
            let mut state = recover_lock(lock);
            while state.pending.is_none() && !state.shutdown && {
                #[cfg(test)]
                {
                    state.blocker.is_none()
                }
                #[cfg(not(test))]
                {
                    true
                }
            } {
                state = wake
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if state.shutdown {
                return;
            }
            #[cfg(test)]
            if let Some((entered, release)) = state.blocker.take() {
                drop(state);
                let _ = entered.send(());
                let _ = release.recv();
                continue;
            }
            state.take_pending().expect("pending job was checked")
        };
        run_job(job, &generation, &current_request, &commands);
    }
}

fn run_job(
    job: Job,
    generation: &AtomicU64,
    current_request: &Mutex<Option<RequestId>>,
    commands: &SyncSender<ProviderCommand>,
) {
    answer_job(
        job,
        generation,
        current_request,
        commands,
        |state, providers, writer, asked, is_current| {
            translate_request(state, providers, writer, asked, is_current)
        },
    );
}

fn answer_job(
    job: Job,
    generation: &AtomicU64,
    current_request: &Mutex<Option<RequestId>>,
    commands: &SyncSender<ProviderCommand>,
    translate: impl FnOnce(
        &Arc<Mutex<WorkerState>>,
        Option<&mut ProvidersSnapshot>,
        &EventWriter,
        Asked,
        &dyn Fn() -> bool,
    ) -> Result<()>,
) {
    let Job {
        state,
        mut providers,
        writer,
        asked,
        generation: job_generation,
    } = job;
    let request_id = asked.request_id();
    // This is the only request thread. It must outlive a panic, and the panic
    // text stays out of the answer because it may quote the user's text.
    let result = catch_unwind(AssertUnwindSafe(|| {
        translate(&state, providers.as_mut(), &writer, asked, &|| {
            generation_is_current(generation, job_generation)
        })
    }))
    .unwrap_or_else(|_| {
        Err(super::request_failure(
            TranslationFailureKind::Internal,
            "the translation stopped unexpectedly",
            Vec::new(),
        ))
    });
    if let Some(snapshot) = providers {
        let _ = commands.send(ProviderCommand::Adopt(snapshot));
    }
    // A successful translation already sent its terminal event. The consumer
    // can start a new request while this job is handing back its provider ledger.
    let cancelled = result.as_ref().is_err_and(|error| {
        !generation_is_current(generation, job_generation) || error.is::<TranslationCancelled>()
    });
    if cancelled {
        let _ = writer.send(&TranslationWorkerEvent::Cancelled { request_id });
    } else if let Err(error) = result {
        let failure = error
            .downcast_ref::<super::TranslationRequestFailure>()
            .map(|failure| failure.0.clone())
            .unwrap_or_else(|| {
                let has_model = recover_lock(&state).selected_tier.is_some();
                TranslationFailureReport {
                    kind: if has_model {
                        TranslationFailureKind::Internal
                    } else {
                        TranslationFailureKind::LocalModelMissing
                    },
                    provider_id: None,
                    retry_after_ms: None,
                    required_catalog_id: None,
                    detail: format!("{error:#}"),
                    attempts: Vec::new(),
                }
            });
        let _ = writer.send(&TranslationWorkerEvent::RequestFailed {
            request_id,
            failure,
        });
    }
    let mut active = recover_lock(current_request);
    if *active == Some(request_id) {
        *active = None;
    }
}

fn join_with_deadline(
    thread: Option<JoinHandle<()>>,
    finished: &Receiver<()>,
    timeout: Duration,
) -> bool {
    let Some(thread) = thread else {
        return true;
    };
    if finished.recv_timeout(timeout).is_err() {
        drop(thread);
        return false;
    }
    let _ = thread.join();
    true
}

fn generation_is_current(generation: &AtomicU64, job_generation: u64) -> bool {
    generation.load(Ordering::Acquire) == job_generation
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use super::{
        ProviderActorHandle, ProviderCommand, QueueState, generation_is_current, join_with_deadline,
    };
    use crate::providers::Providers;

    fn screen_request(
        request_id: rust_protocol::RequestId,
        text: &str,
        glossary: crate::GlossaryActor,
    ) -> crate::Asked {
        use rust_protocol::{PhysicalRect, ScreenTextBlock, SourceContext, TranslationLanguage};

        crate::Asked::Blocks {
            request_id,
            base_revision: 7,
            blocks: vec![ScreenTextBlock {
                block_id: "a".into(),
                source_text: text.into(),
                bounds: PhysicalRect {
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
            }],
            context: SourceContext::default(),
            source_language: Some(TranslationLanguage::English),
            target_language: Some(TranslationLanguage::Russian),
            language_policy: Default::default(),
            glossary,
        }
    }

    #[test]
    fn completed_screen_request_is_not_cancelled_while_adopting_its_provider_snapshot() {
        use rust_protocol::{RequestId, TranslationWorkerEvent};
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            crate::GlossaryActor::start(directory.path().join("glossary.json")).unwrap();
        let request_id = RequestId::new();
        let next_id = RequestId::new();
        let generation = Arc::new(AtomicU64::new(1));
        let current = Arc::new(Mutex::new(Some(request_id)));
        let providers = Providers::new(directory.path().join("credentials.dat"));
        let (events, received) = mpsc::channel();
        let job = super::Job {
            state: Arc::new(Mutex::new(
                crate::WorkerState::new(history.clone()).unwrap(),
            )),
            providers: Some(providers.snapshot()),
            writer: crate::EventWriter { events },
            asked: screen_request(request_id, "42", glossary.clone()),
            generation: 1,
        };
        let (commands, adopt) = mpsc::sync_channel(0);
        let worker_generation = Arc::clone(&generation);
        let worker_current = Arc::clone(&current);
        let worker = thread::spawn(move || {
            super::run_job(job, &worker_generation, &worker_current, &commands)
        });
        let timeout = Duration::from_secs(2);
        assert!(matches!(
            received.recv_timeout(timeout),
            Ok(TranslationWorkerEvent::ScreenBlockPartial { request_id: id, .. }) if id == request_id
        ));
        assert!(matches!(
            received.recv_timeout(timeout),
            Ok(TranslationWorkerEvent::ScreenBlocksCompleted { request_id: id, .. }) if id == request_id
        ));
        // The consumer starts the next request after observing completion.
        // Adopt cannot return to the old worker until we receive it below.
        generation.fetch_add(1, Ordering::AcqRel);
        *current.lock().unwrap() = Some(next_id);
        assert!(matches!(
            adopt.recv_timeout(timeout),
            Ok(ProviderCommand::Adopt(_))
        ));
        worker.join().unwrap();
        history.shutdown();
        history_thread.join().unwrap();
        glossary.shutdown();
        glossary_thread.join().unwrap();
        assert_eq!(*current.lock().unwrap(), Some(next_id));
        let extra: Vec<_> = received.try_iter().collect();
        assert!(extra.is_empty(), "events after completion: {extra:?}");
    }

    #[test]
    fn superseded_text_failure_emits_only_cancelled() {
        use rust_protocol::{RequestId, TranslationWorkerEvent};
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let request_id = RequestId::new();
        let (events, received) = mpsc::channel();
        let (commands, _receiver) = mpsc::sync_channel(0);
        let job = super::Job {
            state: Arc::new(Mutex::new(
                crate::WorkerState::new(history.clone()).unwrap(),
            )),
            providers: None,
            writer: crate::EventWriter { events },
            asked: crate::Asked::Text {
                request_id,
                text: String::new(),
                source_language: None,
                target_language: None,
                language_policy: Default::default(),
                glossary: None,
                history: history.clone(),
            },
            generation: 1,
        };
        // Empty text produces a genuine NoText error before checking generation.
        super::run_job(job, &AtomicU64::new(2), &Mutex::new(None), &commands);
        history.shutdown();
        history_thread.join().unwrap();
        assert!(matches!(
            received.try_recv(),
            Ok(TranslationWorkerEvent::Cancelled { request_id: id }) if id == request_id
        ));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_panic_fails_its_request_and_the_thread_answers_the_next_one() {
        use rust_protocol::{RequestId, TranslationFailureKind, TranslationWorkerEvent};
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            crate::GlossaryActor::start(directory.path().join("glossary.json")).unwrap();
        let state = Arc::new(Mutex::new(
            crate::WorkerState::new(history.clone()).unwrap(),
        ));
        let providers = Providers::new(directory.path().join("credentials.dat"));
        let generation = AtomicU64::new(1);
        let current = Mutex::new(None);
        let (events, received) = mpsc::channel();
        let (commands, adopted) = mpsc::sync_channel(2);
        let start = |text| {
            let request_id = RequestId::new();
            *current.lock().unwrap() = Some(request_id);
            let job = super::Job {
                state: Arc::clone(&state),
                providers: Some(providers.snapshot()),
                writer: crate::EventWriter {
                    events: events.clone(),
                },
                asked: screen_request(request_id, text, glossary.clone()),
                generation: 1,
            };
            (request_id, job)
        };

        let (failed_id, job) = start("private text");
        super::answer_job(
            job,
            &generation,
            &current,
            &commands,
            |state, _, writer, _, _| {
                crate::with_request_engine(state, writer, |_| panic!("private text"))
            },
        );
        let event = received.try_recv().unwrap();
        let TranslationWorkerEvent::RequestFailed {
            request_id,
            failure,
        } = event
        else {
            panic!("unexpected event {event:?}");
        };
        assert_eq!(request_id, failed_id);
        assert_eq!(failure.kind, TranslationFailureKind::Internal);
        assert!(!failure.detail.contains("private"));
        assert!(received.try_recv().is_err());
        assert_eq!(*current.lock().unwrap(), None);
        assert!(matches!(adopted.try_recv(), Ok(ProviderCommand::Adopt(_))));

        let (next_id, job) = start("42");
        super::run_job(job, &generation, &current, &commands);
        assert!(received.try_iter().any(|event| matches!(
            event,
            TranslationWorkerEvent::ScreenBlocksCompleted { request_id, .. } if request_id == next_id
        )));
        history.shutdown();
        history_thread.join().unwrap();
        glossary.shutdown();
        glossary_thread.join().unwrap();
    }

    #[test]
    fn screen_direction_failure_keeps_the_unsupported_request_outcome() {
        use rust_protocol::{
            RequestId, TranslationFailureKind, TranslationFailureReport, TranslationLanguage,
            TranslationWorkerEvent,
        };
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            crate::GlossaryActor::start(directory.path().join("glossary.json")).unwrap();
        let state = Arc::new(Mutex::new(
            crate::WorkerState::new(history.clone()).unwrap(),
        ));
        let actor =
            ProviderActorHandle::start(Providers::new(directory.path().join("credentials.dat")))
                .unwrap();
        let (events, received) = mpsc::channel();
        let request_id = RequestId::new();
        let mut asked = screen_request(request_id, "private screenshot wording", glossary.clone());
        let crate::Asked::Blocks {
            target_language, ..
        } = &mut asked
        else {
            unreachable!("the fixture always builds a screen request");
        };
        *target_language = Some(TranslationLanguage::English);
        actor
            .submit(state, crate::EventWriter { events }, asked)
            .unwrap();

        let event = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.shutdown());
        history.shutdown();
        history_thread.join().unwrap();
        glossary.shutdown();
        glossary_thread.join().unwrap();
        let TranslationWorkerEvent::RequestFailed {
            request_id: failed_id,
            failure,
        } = event
        else {
            panic!("unexpected event {event:?}");
        };
        assert_eq!(failed_id, request_id);
        assert_eq!(
            failure,
            TranslationFailureReport {
                kind: TranslationFailureKind::UnsupportedRequest,
                provider_id: None,
                retry_after_ms: None,
                required_catalog_id: None,
                detail: "source and target languages are the same".to_owned(),
                attempts: Vec::new(),
            }
        );
        assert!(received.try_iter().next().is_none());
    }

    #[test]
    fn screen_model_failure_is_typed_and_releases_the_request_lock_and_cold_engine() {
        use rust_protocol::{
            TranslationFailureKind, TranslationLanguage, TranslationTier, TranslationWorkerEvent,
        };
        use std::sync::{Arc, Mutex};
        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            crate::GlossaryActor::start(directory.path().join("glossary.json")).unwrap();
        let mut state = crate::WorkerState::new(history.clone()).unwrap();
        state.installer = rust_model_manager::BundleInstaller::new(directory.path().join("models"));
        state.keep_warm = false;
        state.selected_tier = Some(TranslationTier::Compact);
        let pack = state
            .catalog
            .compact_for_pair(TranslationLanguage::English, TranslationLanguage::Russian)
            .unwrap()
            .clone();
        let expected_pack = pack.id.clone();
        state.engine = Some(rust_translation_engine::TranslationEngine::new(
            pack,
            directory.path().join("models"),
            directory.path().join("runtime"),
        ));
        let state = Arc::new(Mutex::new(state));
        let actor =
            ProviderActorHandle::start(Providers::new(directory.path().join("credentials.dat")))
                .unwrap();
        let (events, received) = mpsc::channel();
        let request_id = rust_protocol::RequestId::new();
        actor
            .submit(
                Arc::clone(&state),
                crate::EventWriter { events },
                screen_request(request_id, "Damage 25", glossary.clone()),
            )
            .unwrap();
        let mut released = false;
        let failure = loop {
            match received
                .recv_timeout(Duration::from_secs(2))
                .expect("actor terminal result without a mutex deadlock")
            {
                TranslationWorkerEvent::LocalModelState { loaded: false, .. } => released = true,
                TranslationWorkerEvent::RequestFailed {
                    request_id: failed_id,
                    failure,
                } => {
                    assert_eq!(failed_id, request_id);
                    break failure;
                }
                other => panic!("unexpected event {other:?}"),
            }
        };
        assert!(actor.shutdown());
        history.shutdown();
        history_thread.join().unwrap();
        glossary.shutdown();
        glossary_thread.join().unwrap();
        assert!(released);
        assert!(state.try_lock().unwrap().engine.is_none());
        assert_eq!(failure.kind, TranslationFailureKind::LocalModelMissing);
        assert_eq!(
            failure.required_catalog_id.as_deref(),
            Some(expected_pack.as_str())
        );
    }

    #[test]
    fn a_rewrite_and_a_translation_do_not_end_each_other() {
        use rust_protocol::{TranslationFailureKind, TranslationWorkerEvent};
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            crate::TranslationHistoryActor::start(directory.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            crate::GlossaryActor::start(directory.path().join("glossary.json")).unwrap();
        let mut state = crate::WorkerState::new(history.clone()).unwrap();
        state.installer = rust_model_manager::BundleInstaller::new(directory.path().join("models"));
        let state = Arc::new(Mutex::new(state));
        let actor =
            ProviderActorHandle::start(Providers::new(directory.path().join("credentials.dat")))
                .unwrap();
        let (events, received) = mpsc::channel();
        let (entered, blocked) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        actor
            .commands
            .send(ProviderCommand::BlockNetwork {
                entered,
                release: released,
            })
            .unwrap();
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        let translation = rust_protocol::RequestId::new();
        let rewrite = rust_protocol::RequestId::new();
        let submit = |asked| {
            actor
                .submit(
                    Arc::clone(&state),
                    crate::EventWriter {
                        events: events.clone(),
                    },
                    asked,
                )
                .unwrap();
        };
        submit(screen_request(translation, "42", glossary.clone()));
        submit(crate::Asked::Rewrite {
            request_id: rewrite,
            text: "um hello".to_owned(),
            services: Arc::new(Mutex::new(crate::RewriteServices::new(
                directory.path().join("rewrite-credentials.dat"),
            ))),
        });

        // The rewrite is answered while the translation still waits.
        match received.recv_timeout(Duration::from_secs(5)).unwrap() {
            TranslationWorkerEvent::RequestFailed {
                request_id,
                failure,
            } => {
                assert_eq!(request_id, rewrite);
                assert_eq!(failure.kind, TranslationFailureKind::LocalModelMissing);
            }
            other => panic!("unexpected event {other:?}"),
        }
        release.send(()).unwrap();
        loop {
            match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                TranslationWorkerEvent::Cancelled { .. } => panic!("nothing was cancelled"),
                TranslationWorkerEvent::ScreenBlocksCompleted { request_id, .. } => {
                    assert_eq!(request_id, translation);
                    break;
                }
                _ => {}
            }
        }
        assert!(actor.shutdown());
        history.shutdown();
        history_thread.join().unwrap();
        glossary.shutdown();
        glossary_thread.join().unwrap();
    }

    #[test]
    fn the_request_queue_has_exactly_one_pending_slot() {
        let mut queue = QueueState::<u64>::default();

        assert_eq!(queue.replace_pending(1), None);
        assert_eq!(queue.replace_pending(2), Some(1));
        assert_eq!(queue.replace_pending(3), Some(2));
        assert_eq!(queue.take_pending(), Some(3));
        assert_eq!(queue.take_pending(), None);
        assert!(!queue.shutdown);
    }

    #[test]
    fn a_superseded_generation_can_never_publish_as_current() {
        let generation = AtomicU64::new(7);
        assert!(generation_is_current(&generation, 7));

        generation.fetch_add(1, Ordering::AcqRel);

        assert!(!generation_is_current(&generation, 7));
        assert!(generation_is_current(&generation, 8));
    }

    #[test]
    fn provider_control_answers_while_the_network_thread_is_blocked() {
        use anyhow::Context;

        let directory = tempfile::tempdir().unwrap();
        let actor = ProviderActorHandle::start(Providers::new(
            directory.path().join("translation-credentials.dat"),
        ))
        .unwrap();
        let (entered_sender, entered) = mpsc::sync_channel(1);
        let (release, release_receiver) = mpsc::sync_channel(1);
        let timeout = Duration::from_secs(5);
        let responses = (|| -> anyhow::Result<_> {
            actor
                .commands
                .send(ProviderCommand::BlockNetwork {
                    entered: entered_sender,
                    release: release_receiver,
                })
                .map_err(|_| anyhow::anyhow!("could not block the network thread"))?;
            entered
                .recv_timeout(timeout)
                .context("network thread did not reach the blocking gate")?;

            let (reply, answer) = mpsc::sync_channel(1);
            actor
                .commands
                .send(ProviderCommand::Statuses { reply })
                .map_err(|_| anyhow::anyhow!("could not ask for provider statuses"))?;
            let (_, statuses) = answer
                .recv_timeout(timeout)
                .context("provider statuses did not arrive while the network thread was blocked")?;

            let (reply, answer) = mpsc::sync_channel(1);
            actor
                .commands
                .send(ProviderCommand::SetCredential {
                    provider_id: "deepl".into(),
                    secret: Some("test-key-123456789".into()),
                    reply,
                })
                .map_err(|_| anyhow::anyhow!("could not submit the credential save"))?;
            let (stored, updated_statuses) = answer
                .recv_timeout(timeout)
                .context("credential save did not answer while the network thread was blocked")?;
            Ok((statuses, stored, updated_statuses))
        })();

        // Disconnecting the gate releases the network thread on both success and timeout.
        drop(release);
        let stopped = actor.shutdown();
        let (statuses, stored, updated_statuses) = responses.unwrap();
        assert!(!statuses.is_empty());
        assert!(stored.is_ok());
        assert!(
            updated_statuses
                .iter()
                .any(|status| status.id == "deepl" && status.has_credential)
        );
        assert!(stopped);
    }

    #[test]
    fn shutdown_does_not_wait_for_a_blocked_network_thread() {
        let (_finished_sender, finished) = mpsc::sync_channel(1);
        let worker = thread::spawn(|| thread::sleep(Duration::from_secs(2)));
        let started = Instant::now();

        assert!(!join_with_deadline(
            Some(worker),
            &finished,
            Duration::from_millis(20)
        ));
        assert!(started.elapsed() < Duration::from_millis(150));
    }

    #[test]
    fn the_real_actor_has_a_bounded_shutdown_while_network_work_is_blocked() {
        let directory = tempfile::tempdir().unwrap();
        let actor = ProviderActorHandle::start(Providers::new(
            directory.path().join("translation-credentials.dat"),
        ))
        .unwrap();
        let (entered_sender, entered) = mpsc::sync_channel(1);
        let (release, release_receiver) = mpsc::sync_channel(1);
        actor
            .commands
            .send(ProviderCommand::BlockNetwork {
                entered: entered_sender,
                release: release_receiver,
            })
            .unwrap();
        entered
            .recv_timeout(Duration::from_secs(1))
            .expect("network thread entered the blocked operation");

        let started = Instant::now();
        assert!(
            !actor.shutdown(),
            "the detached network operation is still blocked"
        );
        assert!(started.elapsed() < Duration::from_millis(600));

        // Let the detached test thread observe the shutdown flag and exit. A
        // real process teardown does the equivalent for an uninterruptible
        // blocking HTTP call.
        let _ = release.send(());
    }
}
