//! Serializes speech model I/O and hands verified files to native inference.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{self, Sender},
    },
    thread,
};

use anyhow::{Context, Result};
use rust_model_manager::{CancelToken, InstallPhase, ModelCatalog, ModelInstallError, ModelTier};
use rust_protocol::{ModelSummary, RequestId, SpeechWorkerEvent};

use crate::{
    inference::InferenceHandle,
    model_io::{ModelIo, ModelIoRequest, ModelIoResult},
};

#[derive(Clone, Copy)]
pub enum EnsureMode {
    DownloadOnly,
    Prepare { announce_selection: bool },
}

pub enum ModelCommand {
    Inventory {
        selected_model_id: String,
    },
    Ensure {
        catalog_id: String,
        mode: EnsureMode,
    },
    Deactivate,
    Remove {
        catalog_id: String,
    },
    Shutdown,
}

struct QueuedCommand {
    command: ModelCommand,
    install_generation: u64,
}

#[derive(Default)]
struct InstallGate {
    generation: u64,
    active: Option<CancelToken>,
}

impl InstallGate {
    fn begin(&mut self, generation: u64) -> Option<CancelToken> {
        if self.generation != generation {
            return None;
        }
        let cancellation = CancelToken::default();
        self.active = Some(cancellation.clone());
        Some(cancellation)
    }

    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(active) = &self.active {
            active.cancel();
        }
    }

    fn finish(&mut self, generation: u64) -> bool {
        self.active = None;
        self.generation == generation
    }
}

fn lock_install_gate(gate: &Mutex<InstallGate>) -> MutexGuard<'_, InstallGate> {
    gate.lock().unwrap_or_else(|error| error.into_inner())
}

pub struct ModelActor {
    commands: Sender<QueuedCommand>,
    installs: Arc<Mutex<InstallGate>>,
    shutdown: CancelToken,
}

impl ModelActor {
    pub fn send(&self, command: ModelCommand) {
        let install_generation = lock_install_gate(&self.installs).generation;
        let _ = self.commands.send(QueuedCommand {
            command,
            install_generation,
        });
    }

    /// Stops the active install and invalidates queued installs.
    pub fn cancel(&self) {
        lock_install_gate(&self.installs).cancel();
    }

    pub fn deactivate(&self) {
        self.cancel();
        self.send(ModelCommand::Deactivate);
    }

    pub fn remove(&self, catalog_id: String) {
        self.cancel();
        self.send(ModelCommand::Remove { catalog_id });
    }

    pub fn shutdown(&self) {
        if !self.shutdown.is_cancelled() {
            self.shutdown.cancel();
            self.cancel();
            self.send(ModelCommand::Shutdown);
        }
    }
}

impl Drop for ModelActor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn start(
    catalog: ModelCatalog,
    models_root: PathBuf,
    events: Sender<SpeechWorkerEvent>,
    inference: InferenceHandle,
) -> Result<ModelActor> {
    let (commands, requests) = mpsc::channel::<QueuedCommand>();
    let installs = Arc::new(Mutex::new(InstallGate::default()));
    let actor_installs = Arc::clone(&installs);
    let shutdown = CancelToken::default();
    let actor_shutdown = shutdown.clone();
    thread::Builder::new()
        .name("speech-model-io".to_owned())
        .spawn(move || {
            let mut model_io = ModelIo::default();
            let mut inventory: Option<Vec<ModelSummary>> = None;
            for request in requests {
                if actor_shutdown.is_cancelled() {
                    break;
                }
                match request.command {
                    ModelCommand::Inventory { selected_model_id } => {
                        let result = if let Some(models) = &inventory {
                            Ok(models.clone())
                        } else {
                            read_inventory(&mut model_io, &actor_shutdown, &selected_model_id)
                        };
                        if actor_shutdown.is_cancelled() {
                            break;
                        }
                        match result {
                            Ok(mut models) => {
                                for model in &mut models {
                                    model.selected = model.catalog_id == selected_model_id;
                                }
                                inventory = Some(models.clone());
                                let _ = events.send(SpeechWorkerEvent::ModelInventory { models });
                            }
                            Err(error) => {
                                let _ = events.send(SpeechWorkerEvent::ModelInventoryFailed {
                                    message: format!("{error:#}"),
                                });
                            }
                        }
                    }
                    ModelCommand::Ensure { catalog_id, mode } => {
                        let request_id = RequestId::new();
                        let cancellation = {
                            let mut gate = lock_install_gate(&actor_installs);
                            let Some(cancellation) = gate.begin(request.install_generation) else {
                                continue;
                            };
                            let _ = events.send(SpeechWorkerEvent::ModelInstallStarted {
                                catalog_id: catalog_id.clone(),
                                request_id,
                            });
                            cancellation
                        };
                        let result = ensure_model(
                            &mut model_io,
                            &cancellation,
                            &catalog,
                            &models_root,
                            &catalog_id,
                            &events,
                        );
                        if result.is_ok() {
                            update_inventory(inventory.as_deref_mut(), &catalog_id, true);
                        } else {
                            // A stopped helper may have committed the artifact just before exit.
                            inventory = None;
                        }

                        // Order the final receipt and native load against cancellation. A
                        // late completion cannot submit a load after the generation changed.
                        let mut gate = lock_install_gate(&actor_installs);
                        let current = gate.finish(request.install_generation);
                        if actor_shutdown.is_cancelled() {
                            break;
                        }
                        let result = if current {
                            result
                        } else {
                            Err(ModelInstallError::Cancelled.into())
                        };
                        match result {
                            Ok(path) => {
                                let _ = events.send(SpeechWorkerEvent::ModelInstalled {
                                    catalog_id: catalog_id.clone(),
                                    path: path.display().to_string(),
                                });
                                if let EnsureMode::Prepare { announce_selection } = mode {
                                    inference.load_model(catalog_id, path, announce_selection);
                                }
                            }
                            Err(error) => {
                                let cancelled = matches!(
                                    error.downcast_ref::<ModelInstallError>(),
                                    Some(ModelInstallError::Cancelled)
                                );
                                let _ = events.send(SpeechWorkerEvent::ModelInstallFailed {
                                    catalog_id,
                                    request_id,
                                    cancelled,
                                    message: format!("{error:#}"),
                                });
                            }
                        }
                    }
                    ModelCommand::Deactivate => inference.unload_model(),
                    ModelCommand::Remove { catalog_id } => {
                        if inference.has_active_work() {
                            let _ = events.send(SpeechWorkerEvent::Failed {
                                session_id: None,
                                code: "model_busy".to_owned(),
                                message:
                                    "Finish the active transcription before removing its local model."
                                        .to_owned(),
                                retryable: true,
                                attempts: Vec::new(),
                            });
                            continue;
                        }
                        let result = remove_model(
                            &mut model_io,
                            &actor_shutdown,
                            &catalog,
                            &catalog_id,
                            &inference,
                        );
                        if actor_shutdown.is_cancelled() {
                            break;
                        }
                        match result {
                            Ok(removed_bytes) => {
                                update_inventory(inventory.as_deref_mut(), &catalog_id, false);
                                let _ = events.send(SpeechWorkerEvent::ModelRemoved {
                                    catalog_id,
                                    removed_bytes,
                                    models: Vec::new(),
                                });
                            }
                            Err(error) => {
                                inventory = None;
                                let _ = events.send(SpeechWorkerEvent::Failed {
                                    session_id: None,
                                    code: "model_remove".to_owned(),
                                    message: format!("{error:#}"),
                                    retryable: true,
                                    attempts: Vec::new(),
                                });
                            }
                        }
                    }
                    ModelCommand::Shutdown => break,
                }
            }
        })?;
    Ok(ModelActor {
        commands,
        installs,
        shutdown,
    })
}

pub fn catalog_summaries(catalog: &ModelCatalog, selected: &str) -> Vec<ModelSummary> {
    catalog
        .models
        .iter()
        .map(|model| ModelSummary {
            catalog_id: model.id.clone(),
            display_name: model.display_name.clone(),
            description: model.description.clone(),
            size_bytes: model.total_bytes(),
            installed: false,
            selected: model.id == selected,
            recommended: model.tier == ModelTier::Recommended,
            supports_speech_translation: model.supports_speech_translation,
        })
        .collect()
}

fn read_inventory(
    model_io: &mut ModelIo,
    cancellation: &CancelToken,
    selected_model_id: &str,
) -> Result<Vec<ModelSummary>> {
    match model_io.execute(
        ModelIoRequest::Inventory {
            selected_model_id: selected_model_id.to_owned(),
        },
        cancellation,
        |_| {},
    )? {
        ModelIoResult::Inventory { models } => Ok(models),
        _ => anyhow::bail!("unexpected speech model inventory response"),
    }
}

fn update_inventory(inventory: Option<&mut [ModelSummary]>, catalog_id: &str, installed: bool) {
    if let Some(model) = inventory.and_then(|models| {
        models
            .iter_mut()
            .find(|model| model.catalog_id == catalog_id)
    }) {
        model.installed = installed;
    }
}

fn ensure_model(
    model_io: &mut ModelIo,
    cancellation: &CancelToken,
    catalog: &ModelCatalog,
    models_root: &Path,
    catalog_id: &str,
    events: &Sender<SpeechWorkerEvent>,
) -> Result<PathBuf> {
    let model = catalog
        .find(catalog_id)
        .with_context(|| format!("unknown model: {catalog_id}"))?;
    match model_io.execute(
        ModelIoRequest::Ensure {
            catalog_id: catalog_id.to_owned(),
        },
        cancellation,
        |progress| {
            if progress.phase != InstallPhase::Ready && !cancellation.is_cancelled() {
                let _ = events.send(SpeechWorkerEvent::ModelDownloadProgress {
                    catalog_id: catalog_id.to_owned(),
                    downloaded_bytes: progress.bytes_received,
                    total_bytes: progress.total_bytes,
                });
            }
        },
    )? {
        // The helper and parent have the same executable and catalog. Derive
        // the Windows path locally so it never needs a UTF-8 round trip.
        ModelIoResult::Installed => Ok(models_root.join(&model.artifact.file_name)),
        _ => anyhow::bail!("unexpected speech model installation response"),
    }
}

fn remove_model(
    model_io: &mut ModelIo,
    cancellation: &CancelToken,
    catalog: &ModelCatalog,
    catalog_id: &str,
    inference: &InferenceHandle,
) -> Result<u64> {
    catalog
        .find(catalog_id)
        .with_context(|| format!("unknown model: {catalog_id}"))?;
    inference
        .unload_model_if_and_wait(catalog_id)
        .map_err(anyhow::Error::msg)?;
    match model_io.execute(
        ModelIoRequest::Remove {
            catalog_id: catalog_id.to_owned(),
        },
        cancellation,
        |_| {},
    )? {
        ModelIoResult::Removed { removed_bytes } => Ok(removed_bytes),
        _ => anyhow::bail!("unexpected speech model removal response"),
    }
}

#[cfg(test)]
mod tests {
    use super::InstallGate;

    #[test]
    fn cancellation_fences_an_install_completion_and_queued_work() {
        let mut gate = InstallGate::default();
        let cancelled = gate.begin(0).unwrap();
        gate.cancel();
        assert!(cancelled.is_cancelled());
        assert!(!gate.finish(0));
        assert!(gate.begin(0).is_none());
        let next = gate.begin(1).unwrap();
        assert!(!next.is_cancelled());
        assert!(gate.finish(1));
    }
}
