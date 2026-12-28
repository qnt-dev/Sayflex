use rust_protocol::{InputHostEvent, TranslationWorkerEvent};

use super::{RuntimeEvent, WorkerKind};

#[test]
fn translator_model_wait_expires_independently_of_explicit_pack_install() {
    use std::time::Instant;

    use rust_protocol::{
        RequestId, SpeechOutputMode, TranslationLanguage, TranslationLanguagePolicy,
    };

    use super::{
        AppState, ModelWaitFailure, PendingTranslation, QueuedModelTranslation, SavedSettings,
        SpeechBackend, TRANSLATION_DEADLINE, TranslationOrigin,
    };

    let mut app = AppState::new(
        "unused".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    );
    let started = Instant::now();
    let deadline = started + TRANSLATION_DEADLINE;
    let request_id = RequestId::new();
    app.queued_model_translation = Some(QueuedModelTranslation {
        catalog_id: "fixture".into(),
        request_id,
        pending: PendingTranslation {
            origin: TranslationOrigin::Translator,
            source_text: "text".into(),
            source_language: None,
            target_language: None,
            language_policy: TranslationLanguagePolicy {
                primary: TranslationLanguage::English,
                secondary: TranslationLanguage::German,
            },
            started,
            request_started_unix_ms: 0,
            first_partial_shown: false,
            stable_paragraphs: None,
        },
        model_wait_deadline: None,
    });

    assert!(!app.model_wait_has_timed_out(deadline));
    assert!(
        app.take_failed_translator_wait(ModelWaitFailure::Timeout(deadline))
            .is_none()
    );
    assert!(
        app.take_failed_translator_wait(ModelWaitFailure::WorkerExit)
            .is_none()
    );

    app.queued_model_translation
        .as_mut()
        .unwrap()
        .model_wait_deadline = Some(deadline);
    assert!(!app.model_wait_has_timed_out(started));
    assert!(app.model_wait_has_timed_out(deadline));
    assert_eq!(
        app.take_failed_translator_wait(ModelWaitFailure::Timeout(deadline))
            .map(|queued| queued.request_id),
        Some(request_id)
    );
    assert!(app.queued_model_translation.is_none());
}

#[cfg(feature = "screen-translation")]
#[test]
fn stale_model_wait_timeout_leaves_the_new_screen_request_pending() {
    use std::time::Instant;

    use rust_protocol::{PhysicalRect, RequestId, SpeechOutputMode};

    use super::{
        AppState, ModelWaitFailure, SavedSettings, ScreenTranslationRequest, SpeechBackend,
        TRANSLATION_DEADLINE, WaitingForModel,
    };

    let mut app = AppState::new(
        "unused".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    );
    let old_deadline = Instant::now();
    let request_id = RequestId::new();
    app.queued_screen_translation = Some(WaitingForModel {
        request: ScreenTranslationRequest {
            request_id,
            anchor: PhysicalRect {
                x: 0,
                y: 0,
                width: 20,
                height: 20,
            },
            request_started_unix_ms: 0,
            source_language: None,
            target_language: None,
        },
        deadline: old_deadline + TRANSLATION_DEADLINE,
    });

    assert!(
        app.take_failed_screen_wait(ModelWaitFailure::Timeout(old_deadline))
            .is_none()
    );
    assert_eq!(
        app.take_failed_screen_wait(ModelWaitFailure::WorkerExit)
            .map(|request| request.request_id),
        Some(request_id)
    );
    assert!(app.queued_screen_translation.is_none());
}

#[test]
fn local_selection_model_wait_expires_and_worker_exit_drains_the_next_wait() {
    use std::time::{Duration, Instant};

    use rust_protocol::{RequestId, SpeechOutputMode, TargetSnapshot};

    use super::{
        AppState, ModelWaitFailure, SavedSettings, SelectionReleaseGate,
        SelectionTranslationRequest, SpeechBackend, TRANSLATION_DEADLINE, TranslationDelivery,
        WaitingForModel,
    };

    let mut app = AppState::new(
        "unused".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    );
    let now = Instant::now();
    let queue = |app: &mut AppState, deadline| {
        let request_id = RequestId::new();
        app.selection_release_gates
            .insert(request_id, SelectionReleaseGate::Pending);
        app.queued_selection_translation = Some(WaitingForModel {
            request: SelectionTranslationRequest {
                request_id,
                target: TargetSnapshot::default(),
                text: "selection".into(),
                delivery: TranslationDelivery::Preview,
                request_started_unix_ms: 0,
                source_language: None,
                target_language: None,
            },
            deadline,
        });
        request_id
    };

    let deadline = now + TRANSLATION_DEADLINE;
    let expired = queue(&mut app, deadline);
    assert!(
        app.take_failed_selection_wait(ModelWaitFailure::Timeout(
            deadline - Duration::from_secs(1)
        ))
        .is_none()
    );
    assert!(app.selection_release_gates.contains_key(&expired));
    assert_eq!(
        app.take_failed_selection_wait(ModelWaitFailure::Timeout(deadline))
            .map(|request| request.request_id),
        Some(expired)
    );
    assert!(!app.selection_release_gates.contains_key(&expired));

    let next = queue(&mut app, deadline + TRANSLATION_DEADLINE);
    assert!(
        app.take_failed_selection_wait(ModelWaitFailure::Timeout(deadline))
            .is_none()
    );
    assert_eq!(
        app.take_failed_selection_wait(ModelWaitFailure::WorkerExit)
            .map(|request| request.request_id),
        Some(next)
    );
    assert!(!app.selection_release_gates.contains_key(&next));
    assert!(app.queued_selection_translation.is_none());
}

#[test]
fn speech_install_failure_and_cancel_replace_stale_preparing_footer() {
    use std::{cell::RefCell, rc::Rc};

    use rust_protocol::{ModelSummary, RequestId, SpeechOutputMode, SpeechWorkerEvent};
    use slint::{ComponentHandle, Model};

    use super::{AppState, SavedSettings, SettingsWindow, SpeechBackend, localization::UiLocale};

    i_slint_backend_testing::init_no_event_loop();
    let settings = SettingsWindow::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    let state = Rc::new(RefCell::new(AppState::new(
        "selected".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    )));
    {
        let mut app = state.borrow_mut();
        app.ui_locale = UiLocale::English;
        app.input_ready = true;
        app.speech_worker_ready = true;
        app.models.push(ModelSummary {
            catalog_id: "selected".into(),
            display_name: "Whisper".into(),
            description: String::new(),
            size_bytes: 100,
            installed: true,
            selected: true,
            recommended: true,
            supports_speech_translation: true,
        });
    }

    for (cancelled, status) in [
        (false, "model_install: model file unavailable"),
        (true, "Install cancelled. The partial file is kept."),
    ] {
        let request_id = RequestId::new();
        state
            .borrow_mut()
            .begin_speech_model_install("selected".into(), request_id);
        settings.set_runtime_status("Preparing model".into());

        let result = SpeechWorkerEvent::ModelInstallFailed {
            catalog_id: "selected".into(),
            request_id,
            message: "model file unavailable".into(),
            cancelled,
        };
        assert!(super::handle_speech_install_terminal_event(
            &result,
            &settings.as_weak(),
            &state,
        ));
        assert_eq!(settings.get_runtime_status(), "Not ready");
        assert_eq!(settings.get_overview_statement(), "Not ready");
        assert_eq!(settings.get_overview_sub(), status);
        assert!(state.borrow().models[0].installed);
        let row = settings.get_model_rows().row_data(0).unwrap();
        assert_eq!(row.action, "Retry");
        assert_eq!(row.action_key, "retry");

        super::settings_view::sync_idle_status(&settings.as_weak(), &state);
        assert_eq!(settings.get_runtime_status(), "Not ready");
        assert_eq!(settings.get_indicator_status(), status);
        assert_eq!(settings.get_status_is_a_problem(), !cancelled);
    }
    // A failure of the model that was chosen before says nothing about this one.
    state
        .borrow_mut()
        .begin_speech_model_install("selected".into(), RequestId::new());
    state.borrow_mut().speech_loading_model_id = Some("previous".into());
    super::show_speech_model_load_failure(
        "could not load the encoder".into(),
        &settings.as_weak(),
        &state,
    );
    assert!(state.borrow().selected_speech_install_failure().is_none());

    // Its files are complete, but it cannot be loaded.
    state.borrow_mut().speech_loading_model_id = Some("selected".into());
    super::show_speech_model_load_failure(
        "could not load the encoder".into(),
        &settings.as_weak(),
        &state,
    );
    assert_eq!(settings.get_runtime_status(), "Not ready");
    let refusal = "The chosen speech model did not start. Choose another one on the Models page.";
    assert_eq!(settings.get_overview_sub(), refusal);
    assert!(settings.get_status_is_a_problem());
    assert_eq!(
        state
            .borrow()
            .selected_speech_install_failure()
            .unwrap()
            .status(UiLocale::English),
        refusal
    );

    state
        .borrow_mut()
        .begin_speech_model_install("selected".into(), RequestId::new());
    super::sync_models(&settings.as_weak(), &state);
    assert_eq!(
        settings.get_overview_statement(),
        "Checking and installing speech model"
    );
    assert_eq!(
        settings.get_model_rows().row_data(0).unwrap().action,
        "Cancel"
    );
}

#[test]
fn speech_model_inventory_distinguishes_unchecked_files_and_keeps_current_selection() {
    use std::{cell::RefCell, rc::Rc};

    use rust_protocol::{ModelSummary, SpeechOutputMode, TranscriptionProviderStatus};
    use slint::{ComponentHandle, Model};

    use super::{
        AppState, SavedSettings, SettingsWindow, SpeechBackend, SpeechInventoryCheck,
        localization::UiLocale,
    };

    i_slint_backend_testing::init_no_event_loop();
    let settings = SettingsWindow::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    let state = Rc::new(RefCell::new(AppState::new(
        "chosen".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    )));
    let model = |id: &str, installed: bool| ModelSummary {
        catalog_id: id.into(),
        display_name: id.into(),
        description: String::new(),
        size_bytes: 100,
        installed,
        selected: id == "old",
        recommended: false,
        supports_speech_translation: true,
    };
    {
        let mut app = state.borrow_mut();
        app.ui_locale = UiLocale::English;
        app.input_ready = true;
        app.speech_worker_ready = true;
        app.models = vec![model("chosen", false), model("old", false)];
        app.speech_inventory_check = Some(SpeechInventoryCheck::Pending);
    }
    super::sync_models(&settings.as_weak(), &state);
    let row = settings.get_model_rows().row_data(0).unwrap();
    assert_eq!(row.state, "Checking files");
    assert!(row.action.is_empty());
    assert_eq!(settings.get_overview_statement(), "Checking files");

    {
        let mut app = state.borrow_mut();
        app.speech_inventory_check = Some(SpeechInventoryCheck::Failed);
        app.transcription_providers
            .push(TranscriptionProviderStatus {
                id: "groq".into(),
                position: 0,
                enabled: true,
                available: true,
                has_credential: true,
                detail: String::new(),
                credential_hint: None,
                ..TranscriptionProviderStatus::default()
            });
        assert!(app.speech_path_ready());
    }
    super::sync_models(&settings.as_weak(), &state);
    let row = settings.get_model_rows().row_data(0).unwrap();
    assert_eq!(row.state, "Files not verified");
    assert_eq!(row.action, "Use");
    assert_eq!(settings.get_overview_statement(), "Ready");

    state
        .borrow_mut()
        .apply_speech_inventory(vec![model("chosen", true), model("old", false)]);
    assert!(state.borrow().models[0].selected);
    assert!(!state.borrow().models[1].selected);
    assert!(state.borrow().speech_inventory_check.is_none());
}

#[test]
fn speech_install_terminal_events_affect_only_the_matching_request_and_model() {
    use std::{cell::RefCell, rc::Rc};

    use rust_protocol::{
        ModelSummary, RequestId, SpeechOutputMode, SpeechWorkerEvent, TranscriptionProviderStatus,
    };
    use slint::ComponentHandle;

    use super::{
        AppState, SavedSettings, SettingsWindow, SpeechBackend, localization::UiLocale,
        settings_projection::Download,
    };

    i_slint_backend_testing::init_no_event_loop();
    let settings = SettingsWindow::new().unwrap();
    slint::select_bundled_translation("en").unwrap();
    let state = Rc::new(RefCell::new(AppState::new(
        "selected".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cpu,
        &SavedSettings::default(),
    )));
    {
        let mut app = state.borrow_mut();
        app.ui_locale = UiLocale::English;
        app.speech_worker_ready = true;
        for id in ["selected", "optional"] {
            app.models.push(ModelSummary {
                catalog_id: id.into(),
                display_name: id.into(),
                description: String::new(),
                size_bytes: 100,
                installed: true,
                selected: id == "selected",
                recommended: false,
                supports_speech_translation: true,
            });
        }
    }

    let fail = |catalog_id: &str, request_id: RequestId| {
        super::handle_speech_install_terminal_event(
            &SpeechWorkerEvent::ModelInstallFailed {
                catalog_id: catalog_id.into(),
                request_id,
                message: "fixture".into(),
                cancelled: false,
            },
            &settings.as_weak(),
            &state,
        )
    };
    let optional_request = RequestId::new();
    {
        let mut app = state.borrow_mut();
        app.begin_speech_model_install("optional".into(), optional_request);
        for id in ["optional", "translation-download"] {
            app.downloads.insert(
                id.into(),
                Download {
                    downloaded_bytes: 35,
                    total_bytes: 100,
                },
            );
        }
    }
    settings.set_runtime_status("Preparing model".into());
    assert!(!fail("optional", RequestId::new()));
    assert!(!fail("selected", optional_request));
    assert!(state.borrow().downloads.contains_key("optional"));
    assert!(fail("optional", optional_request));
    assert!(!state.borrow().downloads.contains_key("optional"));
    assert!(
        state
            .borrow()
            .downloads
            .contains_key("translation-download")
    );
    assert_eq!(settings.get_runtime_status(), "Preparing model");
    assert_eq!(settings.get_overview_statement(), "Starting up");

    let selected_request = RequestId::new();
    {
        let mut app = state.borrow_mut();
        app.begin_speech_model_install("selected".into(), selected_request);
        app.transcription_providers
            .push(TranscriptionProviderStatus {
                id: "groq".into(),
                position: 0,
                enabled: true,
                available: true,
                detail: String::new(),
                has_credential: true,
                credential_hint: None,
                ..TranscriptionProviderStatus::default()
            });
    }
    settings.set_runtime_status("Ready".into());
    assert!(fail("selected", selected_request));
    assert_eq!(settings.get_runtime_status(), "Ready");
    assert_eq!(settings.get_overview_statement(), "Ready");
}

fn input_ready(instance_id: u64) -> RuntimeEvent {
    RuntimeEvent::input(
        instance_id,
        InputHostEvent::Ready {
            protocol_version: 1,
        },
    )
}

fn translation_ready(instance_id: u64) -> RuntimeEvent {
    RuntimeEvent::translation(
        instance_id,
        TranslationWorkerEvent::Ready {
            protocol_version: 1,
            selected_catalog_id: None,
            selected_tier: None,
            models: Vec::new(),
        },
    )
}

fn translation_history(instance_id: u64) -> RuntimeEvent {
    RuntimeEvent::translation(
        instance_id,
        TranslationWorkerEvent::History {
            entries: Vec::new(),
        },
    )
}

#[test]
fn buffered_generic_worker_events_cannot_reach_replacement_handlers() {
    type EventFixture = (WorkerKind, fn(u64) -> RuntimeEvent);
    let fixtures: [EventFixture; 3] = [
        (WorkerKind::Input, input_ready),
        (WorkerKind::Translation, translation_ready),
        (WorkerKind::Translation, translation_history),
    ];
    for (expected_kind, event) in fixtures {
        assert!(
            event(41)
                .filter_current_worker(|kind, instance_id| {
                    assert_eq!(kind, expected_kind);
                    instance_id == 42
                })
                .is_none(),
            "stale {expected_kind:?} event reached its replacement"
        );
        let mut checked = false;
        assert!(
            event(42)
                .filter_current_worker(|kind, instance_id| {
                    checked = true;
                    assert_eq!(kind, expected_kind);
                    instance_id == 42
                })
                .is_some()
        );
        assert!(
            checked,
            "matching {expected_kind:?} must also retain its envelope"
        );
    }
}

#[test]
fn exit_events_retain_the_existing_restart_policy_owner() {
    let event = RuntimeEvent::WorkerExited {
        kind: WorkerKind::Input,
        instance_id: 41,
        exit: rust_platform_windows::ProcessExit {
            exit_code: Some(1),
            uptime: std::time::Duration::from_secs(10),
        },
    };
    assert!(
        event
            .filter_current_worker(|_, _| panic!("exit policy is separate"))
            .is_some()
    );
}

#[test]
fn speech_and_ocr_keep_their_instance_gate() {
    for instance_id in [41, 42] {
        let event = RuntimeEvent::Speech {
            instance_id,
            event: rust_protocol::SpeechWorkerEvent::History {
                entries: Vec::new(),
            },
        };
        assert_eq!(
            event
                .filter_current_worker(|kind, id| {
                    assert_eq!(kind, WorkerKind::Speech);
                    id == 42
                })
                .is_some(),
            instance_id == 42
        );
        #[cfg(feature = "screen-translation")]
        {
            let event = RuntimeEvent::Ocr {
                instance_id,
                event: rust_protocol::OcrWorkerEvent::Ready {
                    protocol_version: 1,
                    engine: "fixture".into(),
                },
            };
            assert_eq!(
                event
                    .filter_current_worker(|kind, id| {
                        assert_eq!(kind, WorkerKind::Ocr);
                        id == 42
                    })
                    .is_some(),
                instance_id == 42
            );
        }
    }
}

fn test_state() -> super::AppState {
    super::AppState::new(
        "whisper".into(),
        rust_protocol::SpeechOutputMode::OriginalLanguage,
        super::SpeechBackend::Cpu,
        &super::SavedSettings::default(),
    )
}

#[test]
fn a_lost_speech_process_leaves_no_dictation_that_waits_for_it() {
    use std::time::Instant;

    use rust_app_core::SessionPhase;
    use rust_protocol::{SessionId, TargetSnapshot};

    let mut app = test_state();
    let waiting = SessionId::new();
    app.registry.begin(waiting, 1).unwrap();
    app.registry.end(waiting).unwrap();
    app.release_started.insert(waiting, Instant::now());
    app.targets.insert(waiting, TargetSnapshot::default());
    app.pending_insert_last = Some(super::PendingInsertLast {
        session_id: Some(waiting),
        target: TargetSnapshot::default(),
    });
    let recording = SessionId::new();
    app.registry.begin(recording, 2).unwrap();
    app.indicator_session = Some(recording);
    app.speech_ready = true;
    app.speech_unloading = true;
    assert!(app.speech_worker_is_in_use());

    assert_eq!(app.end_active_dictation(), Some(recording));
    assert_eq!(app.end_active_dictation(), None);
    app.forget_speech_worker();

    assert_eq!(app.registry.phase(waiting), Some(SessionPhase::Failed));
    assert_eq!(app.registry.phase(recording), Some(SessionPhase::Failed));
    assert!(app.targets.is_empty() && app.release_started.is_empty());
    assert!(app.pending_insert_last.is_none());
    assert!(!app.speech_ready);
    // The next dictation must not be refused because of the old one.
    assert!(!app.speech_worker_is_in_use());
    assert!(app.registry.begin(SessionId::new(), 3).is_ok());
}

#[test]
fn a_refused_dictation_says_what_the_services_answered() {
    use rust_protocol::{TranslationAttemptReport, TranslationFailureKind};

    use super::{
        dictation_notice::{Remedy, failure},
        failure_in_words,
        localization::UiLocale,
    };

    let refused = TranslationAttemptReport {
        provider_id: "groq".into(),
        kind: TranslationFailureKind::QuotaExhausted,
        retry_after_ms: Some(864_000),
        detail: String::new(),
    };
    let said = |code: &str, attempts: &[TranslationAttemptReport]| {
        failure_in_words(UiLocale::English, failure(code).unwrap(), attempts)
    };

    let (reason, remedy) = said("transcription_failed", &[refused]);
    assert!(reason.starts_with("Groq: the limit"), "{reason}");
    assert_eq!(remedy, Some(Remedy::Providers));
    // A failure without services keeps its own sentence.
    let (reason, remedy) = said("recording_begin", &[]);
    assert!(!reason.contains("Groq"), "{reason}");
    assert_eq!(remedy, Some(Remedy::SoundSettings));
}

#[test]
fn the_reserve_is_a_service_that_can_really_take_over() {
    use rust_protocol::{ModelSummary, TranscriptionProviderEntry, TranscriptionProviderStatus};

    let mut app = test_state();
    app.transcription_chain = ["local", "groq", "deepgram"]
        .map(|id| TranscriptionProviderEntry {
            id: id.into(),
            enabled: true,
            endpoint: None,
            model: None,
            account: None,
        })
        .into();
    app.transcription_providers = ["local", "groq", "deepgram"]
        .iter()
        .enumerate()
        .map(|(position, id)| TranscriptionProviderStatus {
            id: (*id).into(),
            position,
            enabled: true,
            available: true,
            has_credential: *id == "groq",
            ..TranscriptionProviderStatus::default()
        })
        .collect();

    // No local model on the disk and no key for the other service.
    assert_eq!(app.speech_service_beside("groq"), None);

    app.transcription_providers[2].has_credential = true;
    assert_eq!(app.speech_service_beside("groq"), Some("deepgram"));

    app.models.push(ModelSummary {
        catalog_id: app.selected_model_id.clone(),
        display_name: "Whisper".into(),
        description: String::new(),
        size_bytes: 100,
        installed: true,
        selected: true,
        recommended: false,
        supports_speech_translation: true,
    });
    assert_eq!(app.speech_service_beside("groq"), Some("local"));

    app.transcription_chain[0].enabled = false;
    app.transcription_chain[2].enabled = false;
    assert_eq!(app.speech_service_beside("groq"), None);
}

#[test]
fn the_speech_engine_is_not_changed_during_work() {
    use rust_protocol::SessionId;

    let mut app = test_state();
    assert!(!app.speech_worker_is_in_use());
    let session = SessionId::new();
    app.registry.begin(session, 1).unwrap();
    assert!(app.speech_worker_is_in_use());
    app.registry.fail(session).unwrap();
    assert!(!app.speech_worker_is_in_use());
    app.speech_unloading = true;
    assert!(app.speech_worker_is_in_use());
}

#[test]
fn a_failed_dictation_is_explained_unless_nobody_spoke() {
    use super::{
        dictation_notice::{Remedy, failure},
        localization::UiText,
    };

    assert!(failure("no_speech").is_none());
    assert!(matches!(
        failure("recording_begin"),
        Some((UiText::DictationNoMicrophone, Some(Remedy::SoundSettings)))
    ));
    assert!(matches!(
        failure("transcription_failed"),
        Some((UiText::DictationServiceFailed, Some(Remedy::Providers)))
    ));
    assert!(matches!(
        failure("transcription"),
        Some((UiText::DictationModelFailed, Some(Remedy::Models)))
    ));
}

#[test]
fn the_filler_choice_survives_a_restart() {
    use rust_protocol::FillerCleanup;

    use super::settings_document::{SavedSettings, parse_settings};

    assert_eq!(
        parse_settings(b"{}").filler_cleanup,
        FillerCleanup::default()
    );
    let mut app = test_state();
    app.filler_cleanup = FillerCleanup::Phrases;
    let document = serde_json::to_vec(&SavedSettings::from_state(&app)).unwrap();
    assert_eq!(
        parse_settings(&document).filler_cleanup,
        FillerCleanup::Phrases
    );
}
