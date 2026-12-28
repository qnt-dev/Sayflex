//! The settings window and the other windows the user interacts with directly.
//!
//! Wiring, not deciding: every callback here turns a click into a change of
//! state and a command to a worker, and every `sync_` function turns state back
//! into what the window shows. The rules those changes obey live elsewhere.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Instant,
};

use rust_app_core::{
    LayoutDirection, build_layout_candidates,
    hotkeys::{format_hotkey, validate as validate_hotkeys},
};
#[cfg(feature = "screen-translation")]
use rust_protocol::GlossaryOrigin;
use rust_protocol::{
    DictationLanguage, HistoryEntry, HotkeyAction, HotkeyBindings, HotkeyConfiguration,
    HotkeyModifiers, HotkeyRejection, HotkeySpec, InputHostCommand, RequestId, SpeechOutputMode,
    SpeechWorkerCommand, TargetSnapshot, TranscriptionProviderEntry, TranslationLanguage,
    TranslationLanguagePolicy, TranslationProviderEntry, TranslationWorkerCommand,
};
use slint::{
    ComponentHandle, Model, ModelRc, PhysicalPosition, SharedString, VecModel,
    winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{
            event::{ElementState, WindowEvent},
            keyboard::{KeyCode, ModifiersState, PhysicalKey},
        },
    },
};

use crate::{
    ActionPalette, AppState, AppTray, Fact, HISTORY_LIMIT, HistoryRow, HotkeyRow,
    MAX_TRANSLATION_BLUR_RADIUS, ModelRow, PendingCredential, PendingSelection, PendingTranslation,
    QueuedModelMatch, QueuedModelTranslation, RecordingOverlays, RuntimeEvent, SelectionChooser,
    SelectionTranslationRequest, SettingsWindow, SpeechInventoryCheck, TextActionMode,
    TranslationDelivery, TranslationOrigin, TranslatorWindow, begin_selection_translation,
    configure_standard_app_window, discard_matching_queued_model_translation,
    dispatch_or_defer_selection_replacement, dispatch_runtime_event, flow_sphere,
    localization::{UiLocale, UiText, active_locale, render, text},
    native_window_handle,
    overlay_presenter::OverlayPresenter,
    providers_view::{
        Kind, SaveRefused, apply_chain, begin_provider_draft_save, cancel_provider_draft_save,
        check_provider_configuration, check_provider_extra,
        check_translation_provider_configuration, discard_provider_draft, edit_provider_draft,
        has_key, locate, provider_credential_pending, provider_extra_retry_allowed,
        row_display_name_localized, save_provider_configuration, send_credential,
        show_rewrite_service_status, split_row_id, sync_provider_draft_busy, sync_providers,
        takes_recordings, update_provider_draft,
    },
    pulse_matrix::PulseMatrixPalette,
    rewriting_view,
    settings_document::save_settings,
    settings_projection::{
        departure_badge_localized, departures, history_row_localized, privacy_claim_localized,
        speech_download_overview_localized, speech_model_row_localized, tone,
        translation_model_hint_localized, translation_model_row_localized,
        translation_model_title_localized,
    },
    slint_window_handle,
    speech_backend::SpeechBackendPreference,
    translation_view::{TranslationPreviewRegistry, adaptive_text_panel_height},
    translator_copy::{CopyFeedback, CopyReceipt},
    unix_ms,
    visualizer::{
        BroadcastMicPalette, CircularSpectrumPalette, IndicatorAnimation, VisualizerStyle,
        WritingSlateSurface,
    },
    worker_supervisor::Workers,
};
#[cfg(feature = "screen-translation")]
use crate::{GlossaryRow, glossary_view::GlossaryViewState};

#[cfg(feature = "screen-translation")]
pub(crate) fn wire_contextual_translation_settings(settings: &SettingsWindow) {
    settings.on_search_glossary(|query| {
        dispatch_runtime_event(RuntimeEvent::GlossarySearchRequested(query.to_string()));
    });
    settings.on_save_glossary_entry(|entry_id, source, translation| {
        dispatch_runtime_event(RuntimeEvent::GlossarySaveRequested {
            entry_id: entry_id.to_string(),
            source: source.to_string(),
            translation: translation.to_string(),
        });
    });
    settings.on_delete_glossary_entry(|entry_id| {
        dispatch_runtime_event(RuntimeEvent::GlossaryDeleteRequested(entry_id.to_string()));
    });
    settings.on_retry_glossary_action(|| {
        dispatch_runtime_event(RuntimeEvent::GlossaryRetryRequested);
    });
    settings.on_set_screenshot_retention_enabled(|enabled| {
        dispatch_runtime_event(RuntimeEvent::ScreenshotRetentionChanged(enabled));
    });
    settings.on_delete_screenshots_now(|| {
        dispatch_runtime_event(RuntimeEvent::DeleteStoredScreenshots);
    });
    settings.on_open_latest_screen_translation(|| {
        dispatch_runtime_event(RuntimeEvent::OpenLatestScreenTranslation);
    });
}

#[cfg(feature = "screen-translation")]
pub(crate) fn sync_glossary(settings: &slint::Weak<SettingsWindow>, view: &GlossaryViewState) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let rows = view
        .entries()
        .iter()
        .map(|entry| GlossaryRow {
            entry_id: entry.entry_id.as_str().into(),
            source: entry.source_phrase.as_str().into(),
            translation: entry.approved_translation.as_str().into(),
            languages: format!(
                "{} → {}",
                entry.source_language.code().to_ascii_uppercase(),
                entry.target_language.code().to_ascii_uppercase()
            )
            .into(),
            context: glossary_context_label(&entry.context).into(),
            example: entry.examples.first().map_or("", String::as_str).into(),
            origin: match entry.origin {
                GlossaryOrigin::Corrected => "corrected",
                GlossaryOrigin::Confirmed => "confirmed",
            }
            .into(),
            updated: entry.updated_unix_ms.to_string().into(),
        })
        .collect::<Vec<_>>();
    settings.set_glossary_rows(ModelRc::new(VecModel::from(rows)));
    settings.set_glossary_problem(view.error().unwrap_or_default().into());
    settings.set_glossary_can_retry(view.can_retry());
}

#[cfg(feature = "screen-translation")]
fn glossary_context_label(context: &rust_protocol::SourceContext) -> String {
    [
        context.domain.as_deref(),
        context.application_id.as_deref(),
        context.document_name.as_deref(),
        context.window_title.as_deref(),
        context.site_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or_default()
    .to_owned()
}

// Whole mouse-wheel detents use the tested immediate path; Slint still owns
// hit-testing, clamping and editor/list routing. Other wheel input stays native.
fn settings_window_event_handler(
    settings_weak: slint::Weak<SettingsWindow>,
    state: Rc<RefCell<AppState>>,
    hotkey_draft: Rc<Cell<Option<(i32, HotkeySpec)>>>,
) -> impl Fn(&WindowEvent) -> EventResult {
    let modifiers = Rc::new(Cell::new(ModifiersState::default()));
    let wheel_scroll = RefCell::new(crate::wheel_scroll::WheelScroll::default());
    move |event| {
        let Some(settings) = settings_weak.upgrade() else {
            return EventResult::Propagate;
        };
        // The visualizer preview rests while the window is minimized, and a
        // window that comes back reports its size.
        if matches!(event, WindowEvent::Resized(size) if size.width > 0 && size.height > 0) {
            crate::visualizer::wake_animation();
        }
        if matches!(
            wheel_scroll.borrow_mut().handle_event(&settings, event),
            EventResult::PreventDefault
        ) {
            return EventResult::PreventDefault;
        }
        if let WindowEvent::ModifiersChanged(next) = event {
            modifiers.set(next.state());
            return EventResult::Propagate;
        }
        let index = settings.get_hotkey_capture_index();
        if index < 0 {
            return EventResult::Propagate;
        }
        let WindowEvent::KeyboardInput { event, .. } = event else {
            return EventResult::Propagate;
        };
        if event.state != ElementState::Pressed || event.repeat {
            return EventResult::PreventDefault;
        }
        let PhysicalKey::Code(code) = event.physical_key else {
            set_status_problem(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::InvalidGlobalShortcut,
                ),
            );
            return EventResult::PreventDefault;
        };
        if code == KeyCode::Escape {
            hotkey_draft.set(None);
            settings.set_hotkey_capture_index(-1);
            settings.set_hotkey_capture_label("".into());
            settings.set_hotkey_capture_value("".into());
            settings.set_hotkey_capture_valid(false);
            sync_hotkey_capture_status(&settings_weak, &state, None);
            return EventResult::PreventDefault;
        }
        if matches!(
            code,
            KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        ) {
            return EventResult::PreventDefault;
        }
        let Some(action) = hotkey_action_at(index) else {
            hotkey_draft.set(None);
            settings.set_hotkey_capture_index(-1);
            settings.set_hotkey_capture_value("".into());
            settings.set_hotkey_capture_valid(false);
            sync_hotkey_capture_status(&settings_weak, &state, None);
            return EventResult::PreventDefault;
        };
        let Some(virtual_key) = virtual_key_for_code(code) else {
            set_status_problem(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::AllowedGlobalShortcutKeys,
                ),
            );
            return EventResult::PreventDefault;
        };
        let spec = HotkeySpec {
            modifiers: captured_modifiers(modifiers.get()),
            virtual_key,
        };
        hotkey_draft.set(Some((index, spec)));
        settings.set_hotkey_capture_value(format_hotkey(spec).into());

        let mut bindings = state.borrow().hotkeys.clone();
        bindings.binding_mut(action).spec = spec;
        match validate_hotkeys(&bindings) {
            Ok(()) => {
                settings.set_hotkey_capture_valid(true);
                sync_hotkey_capture_status(&settings_weak, &state, None);
            }
            Err(error) => {
                settings.set_hotkey_capture_valid(false);
                sync_hotkey_capture_status(&settings_weak, &state, Some(error.reason));
            }
        }
        EventResult::PreventDefault
    }
}

pub(crate) const fn translation_language_text(language: TranslationLanguage) -> UiText {
    match language {
        TranslationLanguage::English => UiText::EnglishLanguage,
        TranslationLanguage::Russian => UiText::RussianLanguage,
        TranslationLanguage::Ukrainian => UiText::UkrainianLanguage,
        TranslationLanguage::Spanish => UiText::SpanishLanguage,
        TranslationLanguage::PortugueseBrazil => UiText::PortugueseBrazilLanguage,
        TranslationLanguage::German => UiText::GermanLanguage,
        TranslationLanguage::French => UiText::FrenchLanguage,
        TranslationLanguage::Italian => UiText::ItalianLanguage,
        TranslationLanguage::ChineseSimplified => UiText::ChineseSimplifiedLanguage,
        TranslationLanguage::ChineseTraditional => UiText::ChineseTraditionalLanguage,
        TranslationLanguage::Japanese => UiText::JapaneseLanguage,
        TranslationLanguage::Korean => UiText::KoreanLanguage,
        TranslationLanguage::Hindi => UiText::HindiLanguage,
        TranslationLanguage::Arabic => UiText::ArabicLanguage,
        TranslationLanguage::Polish => UiText::PolishLanguage,
        TranslationLanguage::Czech => UiText::CzechLanguage,
        TranslationLanguage::Turkish => UiText::TurkishLanguage,
    }
}

const fn dictation_language_text(language: DictationLanguage) -> UiText {
    match language {
        DictationLanguage::Auto => UiText::AutoDetect,
        DictationLanguage::English => UiText::EnglishLanguage,
        DictationLanguage::Russian => UiText::RussianLanguage,
        DictationLanguage::Ukrainian => UiText::UkrainianLanguage,
        DictationLanguage::Spanish => UiText::SpanishLanguage,
        DictationLanguage::PortugueseBrazil => UiText::PortugueseBrazilLanguage,
        DictationLanguage::German => UiText::GermanLanguage,
        DictationLanguage::French => UiText::FrenchLanguage,
        DictationLanguage::Italian => UiText::ItalianLanguage,
        DictationLanguage::ChineseSimplified => UiText::ChineseSimplifiedLanguage,
        DictationLanguage::ChineseTraditional => UiText::ChineseTraditionalLanguage,
        DictationLanguage::Japanese => UiText::JapaneseLanguage,
        DictationLanguage::Korean => UiText::KoreanLanguage,
        DictationLanguage::Hindi => UiText::HindiLanguage,
        DictationLanguage::Arabic => UiText::ArabicLanguage,
    }
}

/// Both lists, in the order the page shows them: speech models, then the
/// translator. One list because the page is about models, and because a
/// `ListView` takes a single `for`.
pub(crate) fn sync_models(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let state = state.borrow();
    let locale = active_locale(state.ui_locale);
    let mut rows: Vec<ModelRow> = state
        .models
        .iter()
        .map(|model| {
            let download = state.downloads.get(&model.catalog_id).copied();
            let mut row = speech_model_row_localized(
                model,
                download,
                state.speech_loaded_model_id.as_deref() == Some(model.catalog_id.as_str()),
                state.removing_models.contains(&model.catalog_id),
                locale,
            );
            if !row.removing {
                if let Some(attempt) = state.speech_install_for(&model.catalog_id) {
                    row.tone = tone::WORKING.into();
                    row.removable = false;
                    if attempt.cancelling {
                        row.state = text(locale, UiText::CancellingSpeechModelInstall).into();
                        row.action = "".into();
                        row.action_key = "".into();
                        row.progress = 0.0;
                    } else {
                        if download.is_none() || model.installed {
                            row.state = text(locale, UiText::CheckingSpeechModelFiles).into();
                        }
                        row.action = text(locale, UiText::Cancel).into();
                        row.action_key = "cancel".into();
                    }
                } else if state
                    .selected_speech_install_failure()
                    .is_some_and(|failure| failure.catalog_id == model.catalog_id)
                {
                    row.state = text(locale, UiText::NotReady).into();
                    row.tone = tone::REFUSED.into();
                    row.action = text(locale, UiText::Retry).into();
                    row.action_key = "retry".into();
                } else if !model.installed
                    && let Some(check) = state.speech_inventory_check
                {
                    let (tone, action, key) = match check {
                        SpeechInventoryCheck::Pending => (tone::WORKING, "", ""),
                        SpeechInventoryCheck::Failed => {
                            (tone::REFUSED, text(locale, UiText::Use), "use")
                        }
                    };
                    row.state = text(locale, check.label()).into();
                    row.tone = tone.into();
                    row.action = action.into();
                    row.action_key = key.into();
                }
            }
            row
        })
        .collect();
    rows.extend(state.translation_models.iter().map(|model| {
        translation_model_row_localized(
            model,
            state.selected_translation_model_id.as_deref() == Some(model.catalog_id.as_str()),
            state.downloads.get(&model.catalog_id).copied(),
            state.translation_loaded_model_id.as_deref() == Some(model.catalog_id.as_str()),
            state.removing_models.contains(&model.catalog_id),
            locale,
        )
    }));
    let current_rows = settings.get_model_rows();
    let stable_rows = current_rows
        .as_any()
        .downcast_ref::<VecModel<ModelRow>>()
        .filter(|model| {
            model.row_count() == rows.len()
                && rows.iter().enumerate().all(|(index, row)| {
                    model.row_data(index).is_some_and(|current| {
                        current.catalog_id == row.catalog_id && current.action_key == row.action_key
                    })
                })
        });
    if let Some(model) = stable_rows {
        // A new ModelRc destroys ListView delegates, including a Cancel button
        // pressed between two download chunks. Update the existing rows so its
        // pointer grab, hover, focus and accessible identity survive progress.
        for (index, row) in rows.into_iter().enumerate() {
            if model.row_data(index).as_ref() != Some(&row) {
                model.set_row_data(index, row);
            }
        }
    } else {
        // A held pointer must never activate a different catalog entry or a
        // newly changed action (for example Cancel becoming Install or Use).
        settings.set_model_rows(ModelRc::new(VecModel::from(rows)));
    }
    // The list and the claim above it come from the same facts, so they are
    // refreshed together: a note saying a model is downloading, next to a list
    // showing it installed, is the window disagreeing with itself.
    sync_overview(&settings, &state);
    let selected_translation_model = state.translation_models.iter().find(|model| {
        state.selected_translation_model_id.as_deref() == Some(model.catalog_id.as_str())
            && model.installed
    });
    settings.set_translation_model_name(
        selected_translation_model
            .map(|model| translation_model_title_localized(model, locale).into_owned())
            .unwrap_or_default()
            .into(),
    );
    settings.set_translation_model_detail(
        selected_translation_model
            .map(|model| translation_model_hint_localized(model, locale))
            .unwrap_or_default()
            .into(),
    );
    set_models_summary(&settings, &state);
}

/// The translation list changes for the same reasons the speech one does, and
/// they are drawn as one list, so they are rebuilt together.
pub(crate) fn sync_translation_models(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    sync_models(settings, state);
}

/// How many models are on disk, for the line beside the heading. A count is a
/// caption, not a figure worth the large-number treatment: it does not change
/// while you are looking at it.
fn set_models_summary(settings: &SettingsWindow, state: &AppState) {
    let locale = active_locale(state.ui_locale);
    if let Some(check) = state.speech_inventory_check {
        settings.set_models_summary(text(locale, check.label()).into());
        return;
    }
    let installed = state.models.iter().filter(|model| model.installed).count()
        + state
            .translation_models
            .iter()
            .filter(|model| model.installed)
            .count();
    settings.set_models_summary(
        match installed {
            0 => text(locale, UiText::NoneInstalledYet).to_owned(),
            1 => text(locale, UiText::OneInstalled).to_owned(),
            many => render(
                locale,
                UiText::ManyInstalled,
                &[("count", &many.to_string())],
            ),
        }
        .into(),
    );
}

pub(crate) fn sync_action_settings(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let state = state.borrow();
    let locale = active_locale(state.ui_locale);

    // ── Dictation ──
    settings.set_speech_backend_index(state.speech_backend_preference.index());
    settings.set_speech_backend_verified(state.speech_ready);
    settings.set_speech_backend_detail(
        state
            .speech_runs_on()
            .map_or_else(
                || text(locale, UiText::NoCompatibleSpeechBackend).to_owned(),
                |active| {
                    if state.speech_ready {
                        render(
                            locale,
                            UiText::BackendVerified,
                            &[("backend", active.display_name())],
                        )
                    } else if state.speech_backend_active != Some(active) {
                        // This model runs in one place. There is no search.
                        text(locale, UiText::SpeechModelPreparing).to_owned()
                    } else {
                        // Chosen is not the same as proved. The warm-up is what
                        // proves it, and until it finishes the line says so.
                        render(
                            locale,
                            UiText::WarmingBackend,
                            &[("backend", active.display_name())],
                        )
                    }
                },
            )
            .into(),
    );
    // The CPU worker always uses the bounded efficient profile. Keep the saved
    // preference so Fast response can resume when a GPU worker is active.
    let fast_release_supported =
        state.speech_runs_on() != Some(crate::speech_backend::SpeechBackend::Cpu);
    let fast_release_enabled = state.fast_release_previews && fast_release_supported;
    settings.set_insertion_mode(
        if state.avoid_clipboard_insertion {
            "typed"
        } else {
            "clipboard"
        }
        .into(),
    );
    settings.set_release_mode(
        if fast_release_enabled {
            "fastest"
        } else {
            "efficient"
        }
        .into(),
    );
    settings.set_release_mode_label(
        text(
            locale,
            if fast_release_enabled {
                UiText::FastResponse
            } else {
                UiText::LowerResourceUse
            },
        )
        .into(),
    );
    settings.set_release_mode_locked(!fast_release_supported);
    settings.set_release_mode_note(
        if fast_release_supported {
            ""
        } else {
            text(locale, UiText::FastResponseRequiresGpu)
        }
        .into(),
    );
    settings.set_history_enabled(state.history_enabled);
    settings.set_output_mode(
        match state.output_mode {
            SpeechOutputMode::OriginalLanguage => "original",
            SpeechOutputMode::TranslateToEnglish => "english",
        }
        .into(),
    );
    settings.set_output_mode_label(
        match state.output_mode {
            SpeechOutputMode::OriginalLanguage => text(locale, UiText::OriginalLanguage),
            SpeechOutputMode::TranslateToEnglish => text(locale, UiText::TranslateToEnglish),
        }
        .into(),
    );
    settings.set_dictation_language(state.dictation_language.code().unwrap_or("auto").into());
    settings.set_dictation_language_label(
        text(locale, dictation_language_text(state.dictation_language)).into(),
    );
    settings.set_dictate_hotkey(format_hotkey(state.hotkeys.dictate.spec).into());
    settings.set_output_mode_locked(!state.speech_translation_supported());
    settings.set_dictation_subtitle(
        if state.speech_path_ready() {
            speech_ready_words(&state, locale)
        } else if state.speech_waits_for_local() {
            text(locale, UiText::LocalSpeechStarting).to_owned()
        } else {
            text(locale, UiText::SpeechServiceUnavailable).to_owned()
        }
        .into(),
    );
    settings.set_dictation_readout(
        if state.speech_path_ready() {
            text(locale, UiText::ReadyTitle)
        } else if state.speech_waits_for_local() {
            text(locale, UiText::StartingUp)
        } else {
            text(locale, UiText::NotReady)
        }
        .into(),
    );
    let shortcut = format_hotkey(state.hotkeys.dictate.spec);
    settings.set_dictation_caption(
        render(locale, UiText::HoldShortcut, &[("shortcut", &shortcut)]).into(),
    );

    // ── Translation ──
    settings.set_translation_enabled(state.translation_enabled);
    settings.set_translation_warm(state.translation_keep_warm);
    settings.set_translation_delivery(
        match state.translation_delivery {
            TranslationDelivery::Preview => "preview",
            TranslationDelivery::Replace => "replace",
            TranslationDelivery::Copy => "copy",
        }
        .into(),
    );
    settings.set_translation_delivery_label(
        match state.translation_delivery {
            TranslationDelivery::Preview => text(locale, UiText::ShowPreview),
            TranslationDelivery::Replace => text(locale, UiText::ReplaceSelection),
            TranslationDelivery::Copy => text(locale, UiText::CopyIt),
        }
        .into(),
    );
    settings.set_text_action_mode(
        match state.text_action_mode {
            TextActionMode::Adaptive => "adaptive",
            TextActionMode::AlwaysPalette => "palette",
        }
        .into(),
    );
    settings.set_text_action_mode_label(
        match state.text_action_mode {
            TextActionMode::Adaptive => text(locale, UiText::TranslateAtOnce),
            TextActionMode::AlwaysPalette => text(locale, UiText::AlwaysAsk),
        }
        .into(),
    );
    settings.set_translation_blur_radius(state.translation_blur_radius as i32);
    settings.set_translation_ready(state.translation_path_ready());
    settings.set_translation_primary_language(
        text(
            locale,
            translation_language_text(state.translation_primary_language),
        )
        .into(),
    );
    settings
        .set_translation_primary_language_value(state.translation_primary_language.code().into());
    settings.set_translation_secondary_language(
        text(
            locale,
            translation_language_text(state.translation_secondary_language),
        )
        .into(),
    );
    settings.set_translation_secondary_language_value(
        state.translation_secondary_language.code().into(),
    );
    settings.set_selection_english_to_russian(state.selection_english_to_russian);

    // ── Visuals ──
    settings.set_selected_visualizer(state.visualizer_style.index());
    settings.set_selected_circular_palette(state.circular_spectrum_palette.index());
    settings.set_selected_broadcast_mic_palette(state.broadcast_mic_palette.index());
    settings.set_selected_flow_sphere_palette(state.flow_sphere_palette.index());
    settings.set_selected_pulse_matrix_palette(state.pulse_matrix_palette.index());
    settings.set_selected_writing_slate_surface(state.writing_slate_surface.index());
    sync_visualizer_copy(&settings, state.visualizer_style);

    // ── Hotkeys ──
    settings.set_hotkey_rows(ModelRc::new(VecModel::from(hotkey_rows(&state))));
    settings.set_hotkeys_summary(hotkeys_summary(&state).into());
    settings.set_hotkeys_summary_signal(!state.hotkey_errors.is_empty());
    settings.set_ui_locale(state.ui_locale.code().into());
    settings.set_ui_locale_label(
        if state.ui_locale == UiLocale::System {
            text(locale, UiText::SystemLanguage)
        } else {
            state.ui_locale.display_name()
        }
        .into(),
    );
    settings.set_today(rust_platform_windows::local_date_line_for_locale(locale.code()).into());

    sync_overview(&settings, &state);
}

/// The subtitle and note beside the visualizer preview.
///
/// Transparent visualizers are drawn on a native surface of their own. That is
/// not decoration, it is why they behave differently, so the page says it.
pub(crate) fn sync_visualizer_copy(settings: &SettingsWindow, style: VisualizerStyle) {
    let style = style.released_or_default();
    let locale = UiLocale::from_code(settings.get_ui_locale().as_str())
        .map(active_locale)
        .unwrap_or(UiLocale::English);
    let (name, caption) = match style {
        VisualizerStyle::BroadcastMic => (
            text(locale, UiText::BroadcastMic),
            text(locale, UiText::VisualMicrophoneDetail),
        ),
        VisualizerStyle::CircularSpectrum => (
            text(locale, UiText::Circular),
            text(locale, UiText::VisualRingDetail),
        ),
        VisualizerStyle::FlowSphere => (
            text(locale, UiText::FlowSphere),
            text(locale, UiText::VisualFlowDetail),
        ),
        VisualizerStyle::PulseMatrix => (
            text(locale, UiText::PulseMatrix),
            text(locale, UiText::VisualPulseMatrixDetail),
        ),
        VisualizerStyle::WritingSlate => (
            text(locale, UiText::WritingSlate),
            text(locale, UiText::VisualWordsDetail),
        ),
        VisualizerStyle::Off => (
            text(locale, UiText::Off),
            text(locale, UiText::VisualNoneDetail),
        ),
        VisualizerStyle::VoiceOrb
        | VisualizerStyle::SymmetricSpectrum
        | VisualizerStyle::FluidRibbon => unreachable!("retired visualizer was normalized"),
    };
    let native =
        style.recording_surface() == Some(crate::visualizer::RecordingSurface::Transparent);
    settings.set_visuals_subtitle(
        render(
            locale,
            UiText::VisualShownWhileRecording,
            &[("visual", name)],
        )
        .into(),
    );
    settings.set_visuals_caption(caption.into());
    settings.set_visuals_note(
        if style == VisualizerStyle::Off {
            text(locale, UiText::VisualDisabledDetail)
        } else if native {
            text(locale, UiText::VisualExternalDetail)
        } else {
            text(locale, UiText::VisualInternalDetail)
        }
        .into(),
    );
}

fn hotkey_rows(state: &AppState) -> Vec<HotkeyRow> {
    let locale = active_locale(state.ui_locale);
    let pending = state.pending_hotkeys.is_some();
    let defaults = HotkeyBindings::default();
    let held = |on: bool| {
        if on {
            (tone::RESTING, text(locale, UiText::Enabled))
        } else {
            (tone::OFF, text(locale, UiText::Off))
        }
    };

    visible_hotkey_actions()
        .iter()
        .copied()
        .map(|action| {
            let binding = *state.hotkeys.binding(action);
            // Whether a chord for this action is live in Windows right now:
            // after a refused edit the previous one still is; after a refused
            // start-up registration nothing is.
            let live = state.registered_hotkeys.binding(action).enabled;
            let rejection = state.hotkey_errors.get(&action).copied();
            let (row_tone, row_state) = if rejection.is_some() && live {
                (tone::WORKING, text(locale, UiText::PreviousShortcutKept))
            } else if rejection.is_some() {
                (tone::REFUSED, text(locale, UiText::Unavailable))
            } else if action == HotkeyAction::PauseResume {
                if state.input_paused {
                    (tone::ACTIVE, text(locale, UiText::Disabled))
                } else {
                    (tone::RESTING, text(locale, UiText::ReadyTitle))
                }
            } else {
                held(binding.enabled)
            };
            let (name, normal_detail) = match action {
                HotkeyAction::Dictate => (
                    text(locale, UiText::Dictation),
                    text(locale, UiText::WhateverYouSpoke),
                ),
                HotkeyAction::InsertLast => (
                    text(locale, UiText::InsertLatestDictation),
                    text(locale, UiText::OnThisDevice),
                ),
                HotkeyAction::CorrectLayout => (
                    text(locale, UiText::CorrectLayout),
                    if binding.enabled {
                        text(locale, UiText::OriginalSelectionActive)
                    } else {
                        text(locale, UiText::SwitchOff)
                    },
                ),
                HotkeyAction::Translate => (
                    text(locale, UiText::TextActions),
                    if binding.enabled {
                        text(locale, UiText::OnSelectedText)
                    } else {
                        text(locale, UiText::SwitchOff)
                    },
                ),
                HotkeyAction::ScreenTranslate => (
                    text(locale, UiText::ScreenTranslation),
                    text(locale, UiText::SelectScreenArea),
                ),
                HotkeyAction::Rewrite => (
                    text(locale, UiText::RewriteAction),
                    text(locale, UiText::RewriteActionDetail),
                ),
                HotkeyAction::PauseResume => (
                    text(locale, UiText::PauseResumeAction),
                    text(locale, UiText::AlwaysAvailable),
                ),
            };
            let detail = rejection
                .map(|reason| {
                    if reason == HotkeyRejection::RegistrationFailed && live {
                        text(locale, UiText::ShortcutAlreadyInUsePreviousKept)
                    } else {
                        hotkey_rejection_detail(locale, reason)
                    }
                })
                .unwrap_or(normal_detail);
            HotkeyRow {
                action: hotkey_action_key(action).into(),
                keys: format_hotkey(binding.spec).into(),
                name: name.into(),
                detail: detail.into(),
                problem: rejection.is_some() && !pending,
                state: if pending {
                    text(locale, UiText::Applying).into()
                } else {
                    row_state.into()
                },
                tone: if pending {
                    tone::WORKING.into()
                } else {
                    row_tone.into()
                },
                enabled: binding.enabled,
                toggle_enabled: !pending && action != HotkeyAction::PauseResume,
                is_default: binding == *defaults.binding(action),
                locked_reason: if pending {
                    text(locale, UiText::WaitingForWindows).into()
                } else {
                    "".into()
                },
                mode: match action {
                    HotkeyAction::Dictate => "recording".into(),
                    HotkeyAction::Translate => "text-action".into(),
                    _ => "".into(),
                },
                mode_value: match action {
                    HotkeyAction::Dictate if state.tap_to_record => {
                        text(locale, UiText::HoldOrTap).into()
                    }
                    HotkeyAction::Dictate => text(locale, UiText::HoldOnly).into(),
                    HotkeyAction::Translate => match state.text_action_mode {
                        TextActionMode::Adaptive => text(locale, UiText::TranslateAtOnce).into(),
                        TextActionMode::AlwaysPalette => text(locale, UiText::AlwaysAsk).into(),
                    },
                    _ => "".into(),
                },
                mode_key: match action {
                    HotkeyAction::Dictate if state.tap_to_record => "tap".into(),
                    HotkeyAction::Dictate => "hold".into(),
                    HotkeyAction::Translate => match state.text_action_mode {
                        TextActionMode::Adaptive => "adaptive".into(),
                        TextActionMode::AlwaysPalette => "palette".into(),
                    },
                    _ => "".into(),
                },
            }
        })
        .collect()
}

pub(crate) fn hotkey_rejection_detail(locale: UiLocale, reason: HotkeyRejection) -> &'static str {
    match reason {
        HotkeyRejection::RegistrationFailed => text(locale, UiText::ShortcutAlreadyInUse),
        HotkeyRejection::Busy => text(locale, UiText::FinishActiveDictation),
        HotkeyRejection::Invalid | HotkeyRejection::Duplicate => {
            text(locale, UiText::ShortcutRejected)
        }
    }
}

/// A startup registration conflict is durable row state, not a global
/// operation that should occupy the footer forever. While the capture editor
/// is open the same message is useful next to the user's current action.
pub(crate) fn hotkey_rejection_global_message(
    locale: UiLocale,
    capture_index: i32,
    reason: Option<HotkeyRejection>,
) -> Option<&'static str> {
    (capture_index >= 0)
        .then_some(reason)
        .flatten()
        .map(|reason| hotkey_rejection_detail(locale, reason))
}

fn hotkeys_summary(state: &AppState) -> String {
    let locale = active_locale(state.ui_locale);
    let actions = visible_hotkey_actions();
    let enabled = actions
        .iter()
        .copied()
        .filter(|action| state.registered_hotkeys.binding(*action).enabled)
        .count();
    if state.input_paused {
        render(
            locale,
            UiText::PausedShortcuts,
            &[("count", &enabled.to_string())],
        )
    } else if state.pending_hotkeys.is_some() {
        text(locale, UiText::ApplyingShortcuts).to_owned()
    } else {
        render(
            locale,
            UiText::ActiveShortcuts,
            &[
                ("count", &enabled.to_string()),
                ("total", &actions.len().to_string()),
            ],
        )
    }
}

#[cfg(feature = "screen-translation")]
const VISIBLE_HOTKEY_ACTIONS: &[HotkeyAction] = &HotkeyAction::ALL;

#[cfg(not(feature = "screen-translation"))]
const VISIBLE_HOTKEY_ACTIONS: &[HotkeyAction] = &[
    HotkeyAction::Dictate,
    HotkeyAction::InsertLast,
    HotkeyAction::CorrectLayout,
    HotkeyAction::Translate,
    HotkeyAction::Rewrite,
    HotkeyAction::PauseResume,
];

fn visible_hotkey_actions() -> &'static [HotkeyAction] {
    VISIBLE_HOTKEY_ACTIONS
}

fn hotkey_action_at(index: i32) -> Option<HotkeyAction> {
    usize::try_from(index)
        .ok()
        .and_then(|index| visible_hotkey_actions().get(index))
        .copied()
}

#[cfg(feature = "screen-translation")]
pub(crate) fn effective_hotkey_bindings(bindings: HotkeyBindings) -> HotkeyBindings {
    bindings
}

#[cfg(not(feature = "screen-translation"))]
pub(crate) fn effective_hotkey_bindings(mut bindings: HotkeyBindings) -> HotkeyBindings {
    bindings.screen_translate.enabled = false;
    bindings
}

const fn hotkey_action_key(action: HotkeyAction) -> &'static str {
    match action {
        HotkeyAction::Dictate => "dictate",
        HotkeyAction::InsertLast => "insert_last",
        HotkeyAction::CorrectLayout => "correct_layout",
        HotkeyAction::Translate => "translate",
        HotkeyAction::ScreenTranslate => "screen_translate",
        HotkeyAction::Rewrite => "rewrite",
        HotkeyAction::PauseResume => "pause_resume",
    }
}

fn submit_hotkey_bindings(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    bindings: HotkeyBindings,
) -> bool {
    let bindings = effective_hotkey_bindings(bindings);
    let locale = active_locale(state.borrow().ui_locale);
    if let Err(error) = validate_hotkeys(&bindings) {
        set_status_problem(settings, hotkey_rejection_detail(locale, error.reason));
        return false;
    }
    {
        let state = state.borrow();
        if !state.input_ready {
            set_status_problem(settings, text(locale, UiText::InputServiceNotReady));
            return false;
        }
        if state.pending_hotkeys.is_some() {
            set_status_problem(settings, text(locale, UiText::ShortcutChangeBusy));
            return false;
        }
    }

    let operation_id = RequestId::new();
    if let Err(error) = workers.input.send(&InputHostCommand::SetHotkeys {
        operation_id,
        configuration: HotkeyConfiguration {
            bindings: bindings.clone(),
        },
    }) {
        set_status_problem(
            settings,
            &render(
                locale,
                UiText::CouldNotApplyShortcuts,
                &[("error", &error.to_string())],
            ),
        );
        return false;
    }
    state.borrow_mut().pending_hotkeys = Some((operation_id, bindings));
    state.borrow_mut().hotkey_errors.clear();
    sync_action_settings(settings, state);
    true
}

fn captured_modifiers(state: ModifiersState) -> HotkeyModifiers {
    HotkeyModifiers {
        control: state.control_key(),
        alt: state.alt_key(),
        shift: state.shift_key(),
        windows: state.super_key(),
    }
}

fn virtual_key_for_code(code: KeyCode) -> Option<u16> {
    Some(match code {
        KeyCode::KeyA => u16::from(b'A'),
        KeyCode::KeyB => u16::from(b'B'),
        KeyCode::KeyC => u16::from(b'C'),
        KeyCode::KeyD => u16::from(b'D'),
        KeyCode::KeyE => u16::from(b'E'),
        KeyCode::KeyF => u16::from(b'F'),
        KeyCode::KeyG => u16::from(b'G'),
        KeyCode::KeyH => u16::from(b'H'),
        KeyCode::KeyI => u16::from(b'I'),
        KeyCode::KeyJ => u16::from(b'J'),
        KeyCode::KeyK => u16::from(b'K'),
        KeyCode::KeyL => u16::from(b'L'),
        KeyCode::KeyM => u16::from(b'M'),
        KeyCode::KeyN => u16::from(b'N'),
        KeyCode::KeyO => u16::from(b'O'),
        KeyCode::KeyP => u16::from(b'P'),
        KeyCode::KeyQ => u16::from(b'Q'),
        KeyCode::KeyR => u16::from(b'R'),
        KeyCode::KeyS => u16::from(b'S'),
        KeyCode::KeyT => u16::from(b'T'),
        KeyCode::KeyU => u16::from(b'U'),
        KeyCode::KeyV => u16::from(b'V'),
        KeyCode::KeyW => u16::from(b'W'),
        KeyCode::KeyX => u16::from(b'X'),
        KeyCode::KeyY => u16::from(b'Y'),
        KeyCode::KeyZ => u16::from(b'Z'),
        KeyCode::Digit0 => u16::from(b'0'),
        KeyCode::Digit1 => u16::from(b'1'),
        KeyCode::Digit2 => u16::from(b'2'),
        KeyCode::Digit3 => u16::from(b'3'),
        KeyCode::Digit4 => u16::from(b'4'),
        KeyCode::Digit5 => u16::from(b'5'),
        KeyCode::Digit6 => u16::from(b'6'),
        KeyCode::Digit7 => u16::from(b'7'),
        KeyCode::Digit8 => u16::from(b'8'),
        KeyCode::Digit9 => u16::from(b'9'),
        KeyCode::Space => 0x20,
        KeyCode::Enter => 0x0D,
        KeyCode::Tab => 0x09,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowUp => 0x26,
        KeyCode::ArrowRight => 0x27,
        KeyCode::ArrowDown => 0x28,
        KeyCode::F1 => 0x70,
        KeyCode::F2 => 0x71,
        KeyCode::F3 => 0x72,
        KeyCode::F4 => 0x73,
        KeyCode::F5 => 0x74,
        KeyCode::F6 => 0x75,
        KeyCode::F7 => 0x76,
        KeyCode::F8 => 0x77,
        KeyCode::F9 => 0x78,
        KeyCode::F10 => 0x79,
        KeyCode::F11 => 0x7A,
        KeyCode::F12 => 0x7B,
        KeyCode::F13 => 0x7C,
        KeyCode::F14 => 0x7D,
        KeyCode::F15 => 0x7E,
        KeyCode::F16 => 0x7F,
        KeyCode::F17 => 0x80,
        KeyCode::F18 => 0x81,
        KeyCode::F19 => 0x82,
        KeyCode::F20 => 0x83,
        KeyCode::F21 => 0x84,
        KeyCode::F22 => 0x85,
        KeyCode::F23 => 0x86,
        KeyCode::F24 => 0x87,
        _ => return None,
    })
}

/// Whether anything is actually coming down the wire.
///
/// Not "is the map non-empty": an entry for a model that is already on disk is
/// a leftover from the last progress report, and Overview announcing a download
/// that finished before the window opened is exactly the kind of claim this
/// page must not make.
fn downloading_now(state: &AppState) -> bool {
    state.downloads.keys().any(|catalog_id| {
        let installed = |installed: bool| !installed;
        state
            .models
            .iter()
            .find(|model| &model.catalog_id == catalog_id)
            .map(|model| installed(model.installed))
            .or_else(|| {
                state
                    .translation_models
                    .iter()
                    .find(|model| &model.catalog_id == catalog_id)
                    .map(|model| installed(model.installed))
            })
            // An id the catalogue does not know is one the worker is still
            // fetching; it cannot be installed if it is not listed.
            .unwrap_or(true)
    })
}

/// Who turns the next recording into text, in the words of a status line.
///
/// A recording that goes to a service must not be called local: the line is
/// where people look to learn where their voice goes.
fn speech_ready_words(state: &AppState, locale: UiLocale) -> String {
    match state.first_transcription_provider() {
        Some(provider) if provider.id != "local" => format!(
            "{} · {}",
            row_display_name_localized(Kind::Speech, &provider.id, locale),
            text(locale, UiText::Ready)
        ),
        _ => text(locale, UiText::LocalSpeechReady).to_owned(),
    }
}

/// The status line while a recording is recognized. No service is named: the
/// worker passes over one that failed a moment ago or that the recording is too
/// long for, and says who did the work when it is done.
pub(crate) fn speech_working_words(state: &AppState) -> &'static str {
    let locale = active_locale(state.ui_locale);
    match state.first_transcription_provider() {
        Some(provider) if provider.id != "local" => text(locale, UiText::RecognizingSpeech),
        _ => text(locale, UiText::ProcessingLocally),
    }
}

/// The output mode and everything that depends on it: not every service
/// translates, so it can decide which one takes a recording.
fn sync_output_change(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    sync_output_mode(settings, state);
    sync_action_settings(settings, state);
    sync_providers(settings, state);
}

/// The claim, the statement and the facts on Overview.
fn sync_overview(settings: &SettingsWindow, state: &AppState) {
    let locale = active_locale(state.ui_locale);
    let leaving = departures(
        &state.transcription_chain,
        |id| takes_recordings(state, id),
        &state.translation_chain,
        |id| has_key(state, Kind::Text, id),
    )
    .with_rewriting(&state.rewrite_chain, |id| has_key(state, Kind::Rewrite, id));
    settings.set_audio_leaves_device(leaving.audio_leaves());
    settings.set_text_leaves_device(leaving.text_leaves());
    settings.set_departure_badge(departure_badge_localized(&leaving, locale).into());
    settings.set_provider_claim(privacy_claim_localized(&leaving, locale).into());

    let selected_model = state
        .models
        .iter()
        .find(|model| model.catalog_id == state.selected_model_id);
    let installed_speech = selected_model.is_some_and(|model| model.installed);
    let model_name = selected_model.map_or(state.selected_model_id.as_str(), |model| {
        model.display_name.as_str()
    });
    let selected_install = state.speech_install_for(&state.selected_model_id);
    let selected_model_missing =
        !installed_speech && selected_install.is_none() && state.speech_inventory_check.is_none();
    let selected_download = speech_download_overview_localized(
        model_name,
        installed_speech,
        state
            .downloads
            .get(&state.selected_model_id)
            .copied()
            .filter(|_| selected_install.is_none_or(|attempt| !attempt.cancelling)),
        locale,
    );
    let speech_path_ready = state.speech_path_ready();
    let speech_waits_for_local = state.speech_waits_for_local();
    let (statement, sub) = if speech_path_ready {
        (
            text(locale, UiText::ReadyTitle).to_owned(),
            speech_ready_words(state, locale),
        )
    } else if let Some(progress) = &selected_download {
        progress.clone()
    } else if let Some(failure) = state.selected_speech_install_failure() {
        (
            text(locale, UiText::NotReady).to_owned(),
            failure.status(locale),
        )
    } else if speech_waits_for_local && let Some(attempt) = selected_install {
        (
            text(locale, attempt.label()).to_owned(),
            model_name.to_owned(),
        )
    } else if speech_waits_for_local
        && !installed_speech
        && let Some(check) = state.speech_inventory_check
    {
        (
            text(locale, check.label()).to_owned(),
            model_name.to_owned(),
        )
    } else if speech_waits_for_local && selected_model_missing {
        (
            text(locale, UiText::OverviewSelectedSpeechMissing).to_owned(),
            model_name.to_owned(),
        )
    } else if speech_waits_for_local && state.speech_reload_on_next_use {
        // Released to free memory, not starting: nothing runs until the user
        // dictates, and then the model loads.
        (
            text(locale, UiText::ReadyTitle).to_owned(),
            text(locale, UiText::OverviewLoadsOnFirstDictation).to_owned(),
        )
    } else if speech_waits_for_local {
        (
            text(locale, UiText::StartingUp).to_owned(),
            render(
                locale,
                UiText::OverviewSpeechPreparing,
                &[("model", model_name)],
            ),
        )
    } else {
        (
            text(locale, UiText::NotReady).to_owned(),
            text(locale, UiText::SpeechServiceUnavailable).to_owned(),
        )
    };
    settings.set_overview_statement(statement.into());
    settings.set_overview_sub(sub.into());

    // The note carries the one thing that wants attention, and its button goes
    // where the thing can be dealt with.
    if let Some((_, detail)) = selected_download {
        // A working cloud route stays ready above; its optional local download
        // still has visible progress here. The action only opens Models.
        // Without a ready route the statement above already shows the
        // progress, so the note does not repeat it.
        let note = if speech_path_ready {
            detail
        } else {
            text(locale, UiText::OverviewDownloadInModels).to_owned()
        };
        settings.set_overview_note(note.into());
        settings.set_overview_note_action(text(locale, UiText::OverviewViewDownload).into());
        settings.set_overview_note_signal(false);
    } else if speech_waits_for_local && selected_model_missing {
        settings.set_overview_note(text(locale, UiText::OverviewSelectedSpeechMissing).into());
        settings.set_overview_note_action(text(locale, UiText::Install).into());
        settings.set_overview_note_signal(true);
    } else if downloading_now(state) {
        settings.set_overview_note(text(locale, UiText::ModelDownloadResume).into());
        settings.set_overview_note_action(text(locale, UiText::OpenModels).into());
        settings.set_overview_note_signal(true);
    } else if state.translation_enabled && !state.translation_path_ready() {
        settings.set_overview_note(text(locale, UiText::TranslationRouteNotReady).into());
        settings.set_overview_note_action(text(locale, UiText::OpenModels).into());
        settings.set_overview_note_signal(false);
    } else {
        settings.set_overview_note("".into());
        settings.set_overview_note_action("".into());
        settings.set_overview_note_signal(false);
    }

    let facts = vec![
        Fact {
            label: text(locale, UiText::SpeechEngine).into(),
            value: state
                .speech_runs_on()
                .map_or_else(
                    || text(locale, UiText::None).to_owned(),
                    |active| active.display_name().to_owned(),
                )
                .into(),
            detail: render(
                locale,
                UiText::Preference,
                &[("value", state.speech_backend_preference.label())],
            )
            .into(),
            signal: state.speech_backend_active.is_none(),
        },
        Fact {
            label: text(locale, UiText::SpeechModel).into(),
            value: state
                .models
                .iter()
                .find(|model| model.catalog_id == state.selected_model_id)
                .map(|model| model.display_name.clone())
                .unwrap_or_else(|| text(locale, UiText::NoneSelected).to_owned())
                .into(),
            detail: "".into(),
            signal: false,
        },
        Fact {
            label: text(locale, UiText::Translation).into(),
            value: if !state.translation_enabled {
                text(locale, UiText::Off).into()
            } else if state.translation_path_ready() {
                text(locale, UiText::Ready).into()
            } else {
                text(locale, UiText::Cold).into()
            },
            detail: "".into(),
            signal: false,
        },
        Fact {
            label: text(locale, UiText::History).into(),
            value: if state.history_enabled {
                render(
                    locale,
                    UiText::KeptOnDevice,
                    &[("count", &state.history.len().to_string())],
                )
                .into()
            } else {
                text(locale, UiText::NotKept).into()
            },
            detail: "".into(),
            signal: false,
        },
    ];
    settings.set_overview_facts(ModelRc::new(VecModel::from(facts)));
}

thread_local! {
    /// The history list is owned once and mutated in place. Replacing the model
    /// on every completion would re-allocate every row and reset the list's
    /// scroll position.
    static HISTORY_ROWS: RefCell<Option<Rc<VecModel<HistoryRow>>>> = const { RefCell::new(None) };
}

pub(crate) fn history_rows_model(settings: &SettingsWindow) -> Rc<VecModel<HistoryRow>> {
    HISTORY_ROWS.with(|model| {
        let mut model = model.borrow_mut();
        if let Some(existing) = model.as_ref() {
            return Rc::clone(existing);
        }
        let created = Rc::new(VecModel::<HistoryRow>::default());
        settings.set_history_rows(ModelRc::from(Rc::clone(&created)));
        *model = Some(Rc::clone(&created));
        created
    })
}

/// Adds one completed transcript to the top of the visible history without
/// rebuilding the other rows. Called only after the insertion command has
/// already been dispatched.
pub(crate) fn prepend_history_row(
    settings: &slint::Weak<SettingsWindow>,
    entry: &HistoryEntry,
    retained: usize,
    locale: crate::localization::UiLocale,
) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let rows = history_rows_model(&settings);
    rows.insert(0, history_row_localized(entry, active_locale(locale)));
    while rows.row_count() > retained {
        rows.remove(rows.row_count() - 1);
    }
}

pub(crate) fn sync_history(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let state = state.borrow();
    let locale = active_locale(state.ui_locale);
    let rows = state
        .history
        .iter()
        .map(|entry| history_row_localized(entry, locale))
        .collect::<Vec<_>>();
    // How many entries there are is a caption under a heading, not a figure
    // worth the large-number treatment: it does not change while you look at
    // it. How many of them left the machine, on the other hand, is worth
    // saying out loud.
    let remote = state
        .history
        .iter()
        .filter(|entry| {
            entry
                .transcript
                .provider
                .as_deref()
                .is_some_and(|provider| provider != "local")
        })
        .count();
    // The worker keeps 250 and hands over as many as were asked for, so a page
    // showing two hundred of them must not report two hundred as the whole of
    // it. Both counts are of what is on this page, and the line says so.
    let shown = rows.len();
    settings.set_history_scope(
        match (shown, remote) {
            (0, _) => text(locale, UiText::NothingKeptYet).to_owned(),
            (total, 0) if total < HISTORY_LIMIT => render(
                locale,
                UiText::AllKeptOnDevice,
                &[("count", &total.to_string())],
            ),
            (total, 0) => render(
                locale,
                UiText::ShowingAllOnDevice,
                &[("count", &total.to_string())],
            ),
            (total, remote) if total < HISTORY_LIMIT => render(
                locale,
                UiText::SomeSentToService,
                &[
                    ("count", &total.to_string()),
                    ("remote", &remote.to_string()),
                ],
            ),
            (total, remote) => render(
                locale,
                UiText::ShowingSomeSent,
                &[
                    ("count", &total.to_string()),
                    ("remote", &remote.to_string()),
                ],
            ),
        }
        .into(),
    );
    history_rows_model(&settings).set_vec(rows);
}

pub(crate) fn sync_output_mode(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    if let Some(settings) = settings.upgrade() {
        let state = state.borrow();
        let locale = active_locale(state.ui_locale);
        settings.set_output_mode(
            match state.output_mode {
                SpeechOutputMode::OriginalLanguage => "original",
                SpeechOutputMode::TranslateToEnglish => "english",
            }
            .into(),
        );
        settings.set_output_mode_label(
            match state.output_mode {
                SpeechOutputMode::OriginalLanguage => text(locale, UiText::OriginalLanguage),
                SpeechOutputMode::TranslateToEnglish => text(locale, UiText::TranslateToEnglish),
            }
            .into(),
        );
        // Whether the choice can be made at all belongs with the choice, so the
        // menu can grey it and say why rather than refusing after the click.
        settings.set_output_mode_locked(!state.speech_translation_supported());
    }
}

pub(crate) fn set_runtime_status(settings: &slint::Weak<SettingsWindow>, message: &str) {
    if let Some(settings) = settings.upgrade() {
        settings.set_runtime_status(message.into());
    }
}

/// How much attention a status line deserves.
///
/// Declared by whoever writes the message. The previous version read English
/// substrings — "could not", "failed" — which missed "Input worker is not
/// ready", missed a protocol mismatch, changed meaning whenever a sentence was
/// reworded, and would classify nothing at all once these strings are
/// translated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Something is happening, or has finished happily.
    Progress,
    /// Something went wrong that the user has to act on.
    Trouble,
}

/// Says what the application is doing, and whether it is in trouble.
///
/// The one place either of those properties is written. Setting the message
/// without the severity left the accent lit after a recovery, or dark through
/// a failure, depending on which of the two was written last.
pub(crate) fn set_status(
    settings: &slint::Weak<SettingsWindow>,
    severity: Severity,
    message: &str,
) {
    if let Some(settings) = settings.upgrade() {
        settings.set_indicator_status(message.into());
        settings.set_status_is_a_problem(severity == Severity::Trouble);
    }
}

/// The common case: reporting progress.
pub(crate) fn set_indicator_status(settings: &slint::Weak<SettingsWindow>, message: &str) {
    set_status(settings, Severity::Progress, message);
}

/// Reporting something the user has to do something about.
pub(crate) fn set_status_problem(settings: &slint::Weak<SettingsWindow>, message: &str) {
    set_status(settings, Severity::Trouble, message);
}

fn ready_to_speak_status(state: &AppState) -> String {
    let shortcut = format_hotkey(state.hotkeys.dictate.spec);
    render(
        active_locale(state.ui_locale),
        UiText::ReadyHoldShortcut,
        &[("shortcut", &shortcut)],
    )
}

fn can_refresh_idle_status(state: &AppState) -> bool {
    state.registry.active_session().is_none()
        && state.pending_hotkeys.is_none()
        && state.pending_insert_last.is_none()
        && state.pending_selection.is_none()
        && state.pending_text_action.is_none()
        && state.pending_selection_captures.is_empty()
        && state.selection_release_gates.is_empty()
        && state.pending_translations.is_empty()
        && state.queued_model_translation.is_none()
        && state.queued_selection_translation.is_none()
        && state.downloads.is_empty()
        && state.pending_credentials.is_empty()
}

/// Rebuild the idle footer after an interface-language change.
///
/// The footer used to retain whatever already-rendered English string happened
/// to be stored in Slint. Active operations keep their precise status; an idle
/// surface is safe to project from the typed Rust state again.
pub(crate) fn sync_idle_status(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    let state = state.borrow();
    if !can_refresh_idle_status(&state) {
        return;
    }

    let locale = active_locale(state.ui_locale);
    let (runtime, severity, indicator) = if state.input_paused {
        (
            text(locale, UiText::InputReady).to_owned(),
            Severity::Progress,
            text(locale, UiText::InputPaused).to_owned(),
        )
    } else if !state.input_ready {
        (
            text(locale, UiText::WorkerUnavailable).to_owned(),
            Severity::Trouble,
            text(locale, UiText::InputWorkerNotReady).to_owned(),
        )
    } else if state.speech_path_ready() {
        (
            text(locale, UiText::ReadyTitle).to_owned(),
            Severity::Progress,
            ready_to_speak_status(&state),
        )
    } else if let Some(failure) = state.selected_speech_install_failure() {
        (
            text(locale, UiText::NotReady).to_owned(),
            if failure.cancelled {
                Severity::Progress
            } else {
                Severity::Trouble
            },
            failure.status(locale),
        )
    } else if state.speech_waits_for_local()
        && let Some(attempt) = state.speech_install_for(&state.selected_model_id)
    {
        (
            text(locale, UiText::PreparingModel).to_owned(),
            Severity::Progress,
            text(locale, attempt.label()).to_owned(),
        )
    } else if state.speech_waits_for_local()
        && state
            .models
            .iter()
            .any(|model| model.catalog_id == state.selected_model_id && !model.installed)
    {
        let (runtime, severity) =
            if state.speech_inventory_check == Some(SpeechInventoryCheck::Pending) {
                (UiText::PreparingModel, Severity::Progress)
            } else {
                (UiText::NotReady, Severity::Trouble)
            };
        let indicator = state.speech_inventory_check.map_or(
            UiText::OverviewSelectedSpeechMissing,
            SpeechInventoryCheck::label,
        );
        (
            text(locale, runtime).to_owned(),
            severity,
            text(locale, indicator).to_owned(),
        )
    } else if state.speech_waits_for_local() {
        (
            text(locale, UiText::PreparingModel).to_owned(),
            Severity::Progress,
            text(locale, UiText::SpeechModelPreparing).to_owned(),
        )
    } else {
        (
            text(locale, UiText::WorkerUnavailable).to_owned(),
            Severity::Trouble,
            text(locale, UiText::NoTranscriptionProviderReady).to_owned(),
        )
    };
    drop(state);
    set_runtime_status(settings, &runtime);
    set_status(settings, severity, &indicator);
}

pub(crate) fn sync_hotkey_capture_status(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    reason: Option<HotkeyRejection>,
) {
    let capture_index = settings
        .upgrade()
        .map_or(-1, |settings| settings.get_hotkey_capture_index());
    let locale = active_locale(state.borrow().ui_locale);
    if let Some(message) = hotkey_rejection_global_message(locale, capture_index, reason) {
        set_status_problem(settings, message);
    } else {
        sync_idle_status(settings, state);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn show_layout_chooser(
    request_id: RequestId,
    target: TargetSnapshot,
    source_text: String,
    settings: &slint::Weak<SettingsWindow>,
    chooser: &slint::Weak<SelectionChooser>,
    chooser_presenter: &OverlayPresenter,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    // A chooser that is still open belongs to an earlier press of the shortcut.
    close_layout_chooser(chooser, chooser_presenter, state, workers, "superseded");
    let candidates = build_layout_candidates(&source_text);
    let locale = active_locale(state.borrow().ui_locale);
    if candidates.is_empty() {
        state
            .borrow_mut()
            .selection_release_gates
            .remove(&request_id);
        set_indicator_status(settings, text(locale, UiText::LayoutConversionUnavailable));
        return;
    }
    if let Some(chooser) = chooser.upgrade() {
        chooser.set_prepared(false);
        let ticket = match chooser_presenter.begin_prepare() {
            Ok(ticket) => ticket,
            Err(error) => {
                rust_app_core::diagnostics::log_line(&format!(
                    "selection_chooser_overlay transition=failed stage=begin_prepare error={error}"
                ));
                release_selection(request_id, state, workers);
                return;
            }
        };
        chooser.set_source_panel_height(adaptive_text_panel_height(
            &source_text,
            82,
            2,
            5,
            15.0,
            16.0,
        ));
        chooser.set_source_text(source_text.into());
        chooser.set_candidate_labels(ModelRc::new(VecModel::from(
            candidates
                .iter()
                .map(|candidate| match candidate.direction {
                    LayoutDirection::ToCyrillic => {
                        SharedString::from(text(locale, UiText::EnglishToCyrillic))
                    }
                    LayoutDirection::ToLatin => {
                        SharedString::from(text(locale, UiText::CyrillicToLatin))
                    }
                })
                .collect::<Vec<_>>(),
        )));
        chooser.set_candidate_texts(ModelRc::new(VecModel::from(
            candidates
                .iter()
                .map(|candidate| SharedString::from(&candidate.text))
                .collect::<Vec<_>>(),
        )));
        state.borrow_mut().pending_selection = Some(PendingSelection {
            request_id,
            target,
            candidates,
        });
        let configured = slint_window_handle(chooser.window())
            .ok_or_else(|| "native selection-chooser HWND is unavailable".to_owned())
            .and_then(|handle| {
                rust_platform_windows::configure_action_window_for_target(
                    handle,
                    target.window_handle,
                )
            });
        if let Err(error) = configured {
            chooser_presenter.abort_prepare(chooser.window(), ticket, "configure", &error);
            state.borrow_mut().pending_selection = None;
            release_selection(request_id, state, workers);
            return;
        }
        chooser.set_prepared(true);
        if let Err(error) = chooser_presenter.await_frame(chooser.window(), ticket) {
            chooser.set_prepared(false);
            chooser_presenter.abort_prepare(chooser.window(), ticket, "await_frame", &error);
            state.borrow_mut().pending_selection = None;
            release_selection(request_id, state, workers);
        }
    }
}

/// Forgets a captured selection that nothing will replace any more.
pub(crate) fn release_selection(
    request_id: RequestId,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) {
    state
        .borrow_mut()
        .selection_release_gates
        .remove(&request_id);
    let _ = workers
        .input
        .send(&InputHostCommand::CancelSelection { request_id });
}

fn close_layout_chooser(
    chooser: &slint::Weak<SelectionChooser>,
    presenter: &OverlayPresenter,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    reason: &str,
) {
    let pending = state.borrow_mut().pending_selection.take();
    if let Some(pending) = pending {
        release_selection(pending.request_id, state, workers);
    }
    if let Some(chooser) = chooser.upgrade() {
        chooser.set_prepared(false);
        presenter.retire(chooser.window(), reason);
    }
}

pub(crate) fn close_action_palette(
    palette: &slint::Weak<ActionPalette>,
    presenter: &OverlayPresenter,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    reason: &str,
) {
    let pending = state.borrow_mut().pending_text_action.take();
    if let Some(pending) = pending {
        release_selection(pending.request_id, state, workers);
    }
    if let Some(palette) = palette.upgrade() {
        palette.set_prepared(false);
        presenter.retire(palette.window(), reason);
    }
}

/// Selects a speech model, installing it first if it is not on disk.
fn choose_speech_model(
    settings_weak: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    catalog_id: &str,
) {
    let Some(model) = state
        .borrow()
        .models
        .iter()
        .find(|model| model.catalog_id == catalog_id)
        .cloned()
    else {
        return;
    };

    let reset_output_mode = {
        let mut state = state.borrow_mut();
        state.selected_model_id.clone_from(&model.catalog_id);
        state.speech_ready = false;
        if !state.speech_translation_supported()
            && state.output_mode == SpeechOutputMode::TranslateToEnglish
        {
            state.output_mode = SpeechOutputMode::OriginalLanguage;
            true
        } else {
            false
        }
    };
    if reset_output_mode {
        let _ = workers.speech.send(&SpeechWorkerCommand::SetOutputMode {
            output_mode: SpeechOutputMode::OriginalLanguage,
        });
        sync_output_change(settings_weak, state);
    }
    let _ = save_settings(&state.borrow());
    let _ = workers.speech.send(&SpeechWorkerCommand::SelectModel {
        catalog_id: model.catalog_id,
    });
}

/// Selects a translation model, downloading it first if it is not on disk.
fn choose_translation_model(
    settings_weak: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    catalog_id: &str,
) {
    let Some(model) = state
        .borrow()
        .translation_models
        .iter()
        .find(|model| model.catalog_id == catalog_id)
        .cloned()
    else {
        return;
    };

    state.borrow_mut().translation_ready = false;
    let mut bindings = state.borrow().hotkeys.clone();
    let mut shortcut_refused = false;
    if !bindings.translate.enabled {
        // The switch on the Translation page and the shortcut are one setting.
        bindings.translate.enabled = true;
        shortcut_refused = !submit_hotkey_bindings(settings_weak, state, workers, bindings);
    }
    let command = if model.installed {
        TranslationWorkerCommand::SelectModel {
            catalog_id: model.catalog_id.clone(),
            keep_warm: state.borrow().translation_keep_warm,
        }
    } else {
        TranslationWorkerCommand::EnsureModel {
            catalog_id: model.catalog_id.clone(),
        }
    };
    if let Err(error) = workers.translation.send(&command) {
        set_indicator_status(
            settings_weak,
            &render(
                active_locale(state.borrow().ui_locale),
                UiText::CouldNotConfigureTranslationModel,
                &[("error", &error.to_string())],
            ),
        );
    } else {
        state.borrow_mut().translation_reload_on_next_use = false;
        // The model row shows the download. Nothing else says that the shortcut
        // stayed off.
        if !shortcut_refused {
            let message = if model.installed {
                UiText::LoadingSelectedTranslationModel
            } else {
                UiText::DownloadingTranslationModel
            };
            set_indicator_status(
                settings_weak,
                text(active_locale(state.borrow().ui_locale), message),
            );
        }
    }
    let _ = save_settings(&state.borrow());
    sync_action_settings(settings_weak, state);
}

fn speech_chain_with_local_disabled(state: &AppState) -> Vec<TranscriptionProviderEntry> {
    let mut chain = if state.transcription_chain.is_empty() {
        state
            .transcription_providers
            .iter()
            .map(|status| TranscriptionProviderEntry {
                id: status.id.clone(),
                enabled: status.enabled,
                endpoint: None,
                model: None,
                account: None,
            })
            .collect()
    } else {
        state.transcription_chain.clone()
    };
    for entry in &mut chain {
        if entry.id == "local" {
            entry.enabled = false;
        }
    }
    chain
}

fn translation_chain_with_local_disabled(state: &AppState) -> Vec<TranslationProviderEntry> {
    let mut chain = if state.translation_chain.is_empty() {
        state
            .translation_providers
            .iter()
            .map(|status| TranslationProviderEntry {
                id: status.id.clone(),
                enabled: status.enabled,
                region: None,
            })
            .collect()
    } else {
        state.translation_chain.clone()
    };
    for entry in &mut chain {
        if entry.id == "local" {
            entry.enabled = false;
        }
    }
    chain
}

/// Starts a destructive model removal only after the local route has been
/// disabled when the selected model owns that route. Commands share one
/// ordered writer per worker, so the unload-causing provider update reaches
/// the actor before the remove request.
fn remove_local_model(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    catalog_id: &str,
) {
    if state.borrow().removing_models.contains(catalog_id) {
        return;
    }

    let speech = state
        .borrow()
        .models
        .iter()
        .find(|model| model.catalog_id == catalog_id)
        .cloned();
    if let Some(model) = speech {
        if !model.installed {
            return;
        }
        if state.borrow().selected_model_id == catalog_id && state.borrow().local_speech_enabled() {
            let chain = speech_chain_with_local_disabled(&state.borrow());
            if let Err(error) =
                workers
                    .speech
                    .send(&SpeechWorkerCommand::SetTranscriptionProviders {
                        providers: chain.clone(),
                    })
            {
                set_status_problem(
                    settings,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::ModelRemoveFailed,
                        &[("error", &error.to_string())],
                    ),
                );
                return;
            }
            {
                let mut app = state.borrow_mut();
                app.transcription_chain = chain;
                app.speech_ready = false;
            }
        }
        if let Err(error) = workers.speech.send(&SpeechWorkerCommand::RemoveModel {
            catalog_id: catalog_id.to_owned(),
        }) {
            set_status_problem(
                settings,
                &render(
                    active_locale(state.borrow().ui_locale),
                    UiText::ModelRemoveFailed,
                    &[("error", &error.to_string())],
                ),
            );
            let _ = save_settings(&state.borrow());
            sync_providers(settings, state);
            return;
        }
    } else {
        let translation = state
            .borrow()
            .translation_models
            .iter()
            .find(|model| model.catalog_id == catalog_id)
            .cloned();
        let Some(model) = translation else { return };
        if !model.installed {
            return;
        }
        if state.borrow().selected_translation_model_id.as_deref()
            == Some(model.catalog_id.as_str())
            && state.borrow().local_translation_enabled()
        {
            let chain = translation_chain_with_local_disabled(&state.borrow());
            if let Err(error) =
                workers
                    .translation
                    .send(&TranslationWorkerCommand::SetTranslationProviders {
                        providers: chain.clone(),
                    })
            {
                set_status_problem(
                    settings,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::ModelRemoveFailed,
                        &[("error", &error.to_string())],
                    ),
                );
                return;
            }
            {
                let mut app = state.borrow_mut();
                app.translation_chain = chain;
                app.translation_ready = false;
            }
        }
        if let Err(error) = workers
            .translation
            .send(&TranslationWorkerCommand::RemoveModel {
                catalog_id: model.catalog_id,
            })
        {
            set_status_problem(
                settings,
                &render(
                    active_locale(state.borrow().ui_locale),
                    UiText::ModelRemoveFailed,
                    &[("error", &error.to_string())],
                ),
            );
            let _ = save_settings(&state.borrow());
            sync_providers(settings, state);
            return;
        }
    }

    state
        .borrow_mut()
        .removing_models
        .insert(catalog_id.to_owned());
    let _ = save_settings(&state.borrow());
    sync_models(settings, state);
    sync_providers(settings, state);
}

pub(crate) fn wire_settings(
    settings: &SettingsWindow,
    translator: &TranslatorWindow,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    recording_overlays: &RecordingOverlays,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
) {
    crate::words_view::install(settings, state, workers);
    crate::files_view::install(settings, state, workers);
    // Capturing a chord and applying it are separate user decisions. The old
    // path submitted the first non-modifier key immediately, leaving no field
    // to confirm what was captured and no Save action to make the boundary
    // clear.
    let hotkey_draft = Rc::new(Cell::new(None::<(i32, HotkeySpec)>));
    {
        let translator = translator.as_weak();
        settings.on_open_translator(move || {
            if let Some(translator) = translator.upgrade() {
                let _ = translator.show();
                configure_standard_app_window(&translator, "Translator");
                translator.window().request_redraw();
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_ui_locale(move |value| {
            let Some(locale) = crate::localization::UiLocale::from_code(&value) else {
                let current = active_locale(state.borrow().ui_locale);
                set_status_problem(
                    &settings_weak,
                    text(current, UiText::InterfaceLanguageUnavailable),
                );
                return;
            };
            let system_locale = rust_platform_windows::user_locale_name();
            if let Err(error) =
                slint::select_bundled_translation(locale.resolved_code(&system_locale))
            {
                set_status_problem(
                    &settings_weak,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::CouldNotSwitchInterface,
                        &[("error", &error.to_string())],
                    ),
                );
                return;
            }
            state.borrow_mut().ui_locale = locale;
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            sync_history(&settings_weak, &state);
            sync_models(&settings_weak, &state);
            sync_providers(&settings_weak, &state);
            sync_idle_status(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        // Four backends shown at once rather than cycled through: the one in
        // force is the answer to "why is this slow", and an answer you have to
        // click three times to read is not one.
        settings.on_select_speech_backend(move |index| {
            let preference = SpeechBackendPreference::from_index(index).unwrap_or_default();
            {
                let app = state.borrow();
                if preference == app.speech_backend_preference
                    && app.speech_backend_active.is_some()
                {
                    return;
                }
                // The switch replaces the process that holds the recording.
                if app.speech_worker_is_in_use() {
                    let locale = active_locale(app.ui_locale);
                    drop(app);
                    set_status_problem(&settings_weak, text(locale, UiText::FinishDictationFirst));
                    sync_action_settings(&settings_weak, &state);
                    return;
                }
            }
            match workers.switch_speech_backend(preference) {
                Ok(active) => {
                    let initialization = {
                        let mut state = state.borrow_mut();
                        state.forget_speech_worker();
                        state.speech_backend_preference = preference;
                        state.speech_backend_active = Some(active);
                        crate::initialize_speech_worker(&workers, &state)
                    };
                    let _ = save_settings(&state.borrow());
                    sync_action_settings(&settings_weak, &state);
                    if let Err(error) = initialization {
                        set_indicator_status(
                            &settings_weak,
                            &render(
                                active_locale(state.borrow().ui_locale),
                                UiText::BackendInitializationFailed,
                                &[("error", &error.to_string())],
                            ),
                        );
                    } else {
                        let locale = active_locale(state.borrow().ui_locale);
                        set_runtime_status(&settings_weak, text(locale, UiText::CheckingBackend));
                        set_indicator_status(
                            &settings_weak,
                            &render(
                                locale,
                                UiText::CheckingNamedBackend,
                                &[("backend", active.display_name())],
                            ),
                        );
                    }
                }
                Err(error) => set_status_problem(
                    &settings_weak,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::BackendChangeFailed,
                        &[("error", &error.to_string())],
                    ),
                ),
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        // One callback, one registration. Slint keeps the last handler given to
        // a callback, so registering this twice — once for speech models, once
        // for the translator — silently threw the first away and left every
        // speech row's Install and Use doing nothing.
        //
        // The row is identified by catalog id, so the handler asks which list it
        // belongs to and does the matching thing.
        settings.on_choose_model(move |catalog_id| {
            let is_speech = state
                .borrow()
                .models
                .iter()
                .any(|model| model.catalog_id == catalog_id.as_str());
            if is_speech {
                choose_speech_model(&settings_weak, &state, &workers, &catalog_id);
            } else {
                choose_translation_model(&settings_weak, &state, &workers, &catalog_id);
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_remove_model(move |catalog_id| {
            remove_local_model(&settings_weak, &state, &workers, &catalog_id);
        });
    }
    {
        let workers = Rc::clone(workers);
        settings.on_refresh_history(move || {
            let _ = workers.speech.send(&SpeechWorkerCommand::GetHistory {
                limit: HISTORY_LIMIT,
            });
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_history_enabled(move |enabled| {
            state.borrow_mut().history_enabled = enabled;
            let _ = workers
                .speech
                .send(&SpeechWorkerCommand::SetHistoryEnabled { enabled });
            let _ = workers
                .translation
                .send(&TranslationWorkerCommand::SetHistoryEnabled { enabled });
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let recording_overlays = recording_overlays.clone();
        let indicator_animation = Rc::clone(indicator_animation);
        settings.on_select_visualizer(move |index| {
            let Some(style) = VisualizerStyle::from_selectable_index(index) else {
                return;
            };
            let session_active = state.borrow().indicator_session.is_some();
            state.borrow_mut().visualizer_style = style;
            if !session_active {
                indicator_animation.borrow_mut().set_style(style);
                recording_overlays.set_style(style);
            }
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::VisualizerUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let recording_overlays = recording_overlays.clone();
        let state = Rc::clone(state);
        settings.on_select_broadcast_mic_palette(move |index| {
            let Some(palette) = BroadcastMicPalette::from_index(index) else {
                return;
            };
            state.borrow_mut().broadcast_mic_palette = palette;
            recording_overlays.set_broadcast_mic_palette(palette);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::BroadcastColourUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let recording_overlays = recording_overlays.clone();
        let state = Rc::clone(state);
        settings.on_select_circular_palette(move |index| {
            let Some(palette) = CircularSpectrumPalette::from_index(index) else {
                return;
            };
            state.borrow_mut().circular_spectrum_palette = palette;
            recording_overlays.set_circular_palette(palette);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::CircularPaletteUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let indicator_animation = Rc::clone(indicator_animation);
        settings.on_select_flow_sphere_palette(move |index| {
            let Some(palette) = flow_sphere::FlowSpherePalette::from_index(index) else {
                return;
            };
            state.borrow_mut().flow_sphere_palette = palette;
            indicator_animation
                .borrow_mut()
                .set_flow_sphere_palette(palette);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::FlowPaletteUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let indicator_animation = Rc::clone(indicator_animation);
        settings.on_select_pulse_matrix_palette(move |index| {
            let Some(palette) = PulseMatrixPalette::from_index(index) else {
                return;
            };
            state.borrow_mut().pulse_matrix_palette = palette;
            indicator_animation
                .borrow_mut()
                .set_pulse_matrix_palette(palette);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::PulseMatrixPaletteUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let recording_overlays = recording_overlays.clone();
        let state = Rc::clone(state);
        settings.on_select_writing_slate_surface(move |index| {
            let Some(surface) = WritingSlateSurface::from_index(index) else {
                return;
            };
            state.borrow_mut().writing_slate_surface = surface;
            recording_overlays.set_writing_slate_surface(surface);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                text(
                    active_locale(state.borrow().ui_locale),
                    UiText::SlateSurfaceUpdated,
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_clear_history(move || {
            // "History cleared" is said only after both workers confirm that
            // their files are gone; the list updates from what they report.
            if state.borrow().history_clear.is_some() {
                return;
            }
            {
                let mut state = state.borrow_mut();
                state.pending_insert_last = None;
                state.history_clear = Some(crate::HistoryClear::default());
            }
            if let Err(error) = workers.speech.send(&SpeechWorkerCommand::ClearHistory) {
                crate::record_history_clear_answer(
                    &settings_weak,
                    &state,
                    crate::HistoryOwner::Speech,
                    Some(error.to_string()),
                );
            }
            if let Err(error) = workers
                .translation
                .send(&TranslationWorkerCommand::ClearHistory)
            {
                crate::record_history_clear_answer(
                    &settings_weak,
                    &state,
                    crate::HistoryOwner::Translation,
                    Some(error.to_string()),
                );
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_move_provider(move |from, to| {
            // The lists are drawn as one, so both ends of a move have to
            // land in the same list: dragging a speech provider into the
            // translation order would be arranging a list it is not in.
            let moved = {
                let mut state = state.borrow_mut();
                let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
                    return;
                };
                let (Some((kind, from)), Some((to_kind, to))) =
                    (locate(&state, from), locate(&state, to))
                else {
                    return;
                };
                if kind != to_kind {
                    return;
                }
                match kind {
                    Kind::Speech => {
                        let entry = state.transcription_chain.remove(from);
                        state.transcription_chain.insert(to, entry);
                    }
                    Kind::Text => {
                        let entry = state.translation_chain.remove(from);
                        state.translation_chain.insert(to, entry);
                    }
                    Kind::Rewrite => {
                        let entry = state.rewrite_chain.remove(from);
                        state.rewrite_chain.insert(to, entry);
                    }
                }
                kind
            };
            apply_chain(moved, &settings_weak, &state, &workers);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_toggle_provider(move |index| {
            let toggled = {
                let mut state = state.borrow_mut();
                let Some((kind, position)) = usize::try_from(index)
                    .ok()
                    .and_then(|index| locate(&state, index))
                else {
                    return;
                };
                // Switching a service off keeps its place and its key. Only the
                // order and this switch decide what is used.
                let enabled = match kind {
                    Kind::Speech => state
                        .transcription_chain
                        .get_mut(position)
                        .map(|entry| &mut entry.enabled),
                    Kind::Text => state
                        .translation_chain
                        .get_mut(position)
                        .map(|entry| &mut entry.enabled),
                    Kind::Rewrite => state
                        .rewrite_chain
                        .get_mut(position)
                        .map(|entry| &mut entry.enabled),
                };
                let Some(enabled) = enabled else {
                    return;
                };
                *enabled = !*enabled;
                (kind, position)
            };
            if toggled.0 == Kind::Rewrite {
                show_rewrite_service_status(&settings_weak, &state, toggled.1);
            }
            apply_chain(toggled.0, &settings_weak, &state, &workers);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_use_provider_only(move |index| {
            let selected = (|| {
                let mut state = state.borrow_mut();
                let (kind, position) = usize::try_from(index)
                    .ok()
                    .and_then(|index| locate(&state, index))?;
                let configured = match kind {
                    Kind::Speech => state
                        .transcription_chain
                        .get(position)
                        .map(|entry| &entry.id),
                    Kind::Text => state.translation_chain.get(position).map(|entry| &entry.id),
                    Kind::Rewrite => state.rewrite_chain.get(position).map(|entry| &entry.id),
                }
                .is_some_and(|id| id == "local" || has_key(&state, kind, id));
                if !configured {
                    return None;
                }
                match kind {
                    Kind::Speech => {
                        for (candidate, entry) in state.transcription_chain.iter_mut().enumerate() {
                            entry.enabled = candidate == position;
                        }
                    }
                    Kind::Text => {
                        for (candidate, entry) in state.translation_chain.iter_mut().enumerate() {
                            entry.enabled = candidate == position;
                        }
                    }
                    Kind::Rewrite => {
                        for (candidate, entry) in state.rewrite_chain.iter_mut().enumerate() {
                            entry.enabled = candidate == position;
                        }
                    }
                }
                Some(kind)
            })();
            let Some(selected) = selected else {
                set_status_problem(
                    &settings_weak,
                    text(
                        active_locale(state.borrow().ui_locale),
                        UiText::ProviderKeyNeededForOnly,
                    ),
                );
                return;
            };
            apply_chain(selected, &settings_weak, &state, &workers);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        // The verb that appears in a row only while something is running. The
        // partial file is kept, so a later attempt resumes rather than starting
        // over — which is why the row says so while it downloads.
        // Cancel belongs to the row it was pressed in. Sending it to both
        // workers and clearing the whole map stopped a download the user had
        // not asked to stop.
        settings.on_cancel_model_install(move |catalog_id| {
            let catalog_id = catalog_id.to_string();
            let is_speech = state
                .borrow()
                .models
                .iter()
                .any(|model| model.catalog_id == catalog_id);
            if is_speech
                && state
                    .borrow()
                    .speech_install_for(&catalog_id)
                    .is_none_or(|attempt| attempt.cancelling)
            {
                return;
            }
            let sent = if is_speech {
                workers
                    .speech
                    .send(&SpeechWorkerCommand::CancelModelInstall)
            } else {
                workers
                    .translation
                    .send(&TranslationWorkerCommand::CancelModelInstall)
            };
            if sent.is_ok() {
                let mut app = state.borrow_mut();
                if is_speech {
                    if let Some(attempt) = app.speech_install_attempt.as_mut() {
                        attempt.cancelling = true;
                    }
                } else {
                    app.downloads.remove(&catalog_id);
                }
            }
            sync_models(&settings_weak, &state);
            set_indicator_status(
                &settings_weak,
                &match sent {
                    Ok(()) => text(
                        active_locale(state.borrow().ui_locale),
                        if is_speech {
                            UiText::CancellingSpeechModelInstall
                        } else {
                            UiText::InstallCancelled
                        },
                    )
                    .to_owned(),
                    Err(error) => render(
                        active_locale(state.borrow().ui_locale),
                        UiText::CouldNotCancelInstall,
                        &[("error", &error.to_string())],
                    ),
                },
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_edit_provider(move |row_id| {
            edit_provider_draft(&settings_weak, &state, &row_id);
            // The stored key can already name the models it may use.
            let ask = split_row_id(&row_id).is_some_and(|(kind, id)| {
                let app = state.borrow();
                kind == Kind::Rewrite && has_key(&app, kind, id)
            });
            if ask {
                rewriting_view::request_models(&settings_weak, &state, &workers, &row_id);
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_load_provider_models(move |row_id| {
            if let Some(settings) = settings_weak.upgrade() {
                settings.set_provider_problem("".into());
            }
            rewriting_view::request_models(&settings_weak, &state, &workers, &row_id);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_update_provider_model(move |row_id, model| {
            rewriting_view::edit_model(&settings_weak, &state, &row_id, &model);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_update_provider_draft(move |row_id, secret, extra| {
            rewriting_view::forget_models_of_other_address(&settings_weak, &state, &row_id, &extra);
            update_provider_draft(&state, &row_id, &secret, &extra);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_discard_provider_draft(move |row_id| {
            discard_provider_draft(&settings_weak, &state, &row_id);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_save_provider(move |row_id, secret, extra| {
            let row_id = row_id.to_string();
            if provider_credential_pending(&state.borrow(), &row_id) {
                return;
            }
            update_provider_draft(&state, &row_id, &secret, &extra);
            // Which list this row is in, and which service inside it. The two
            // lists both have an `azure` and a `local`, so a bare id would let
            // a translation key be stored against the speech service.
            let Some((kind, provider_id)) = split_row_id(&row_id) else {
                return;
            };
            let provider_id = provider_id.to_owned();
            let retry = secret.trim().is_empty()
                && provider_extra_retry_allowed(&state.borrow(), kind, &provider_id);
            let checked = match kind {
                Kind::Rewrite => rewriting_view::check_form(&state.borrow(), &provider_id, retry)
                    .map(|form| (form.secret, form.address, form.model)),
                _ if retry => check_provider_extra(kind, &provider_id, &extra)
                    .map(|extra| (None, extra, None)),
                Kind::Speech => check_provider_configuration(&provider_id, &secret, &extra)
                    .map(|(secret, extra)| (Some(secret), extra, None)),
                Kind::Text => {
                    check_translation_provider_configuration(&provider_id, &secret, &extra)
                        .map(|(secret, extra)| (Some(secret), extra, None))
                }
            };
            let (secret, extra, model) = match checked {
                Ok(values) => values,
                Err(reason) => {
                    if let Some(settings) = settings_weak.upgrade() {
                        let locale = active_locale(state.borrow().ui_locale);
                        let message = match reason {
                            SaveRefused::KeyRequired => {
                                text(locale, UiText::ProviderKeyRequired).to_owned()
                            }
                            SaveRefused::FieldRequired(field) => {
                                let field = match field.as_str() {
                                    "Account" => text(locale, UiText::Account),
                                    "Region" => text(locale, UiText::Region),
                                    "Endpoint" => text(locale, UiText::Endpoint),
                                    "Model" => text(locale, UiText::LanguageModel),
                                    _ => &field,
                                };
                                render(locale, UiText::ProviderFieldRequired, &[("field", field)])
                            }
                            SaveRefused::InsecureEndpoint => {
                                text(locale, UiText::ProviderEndpointHttps).to_owned()
                            }
                            SaveRefused::InvalidAddress => {
                                text(locale, UiText::RewriteAddressInvalid).to_owned()
                            }
                            SaveRefused::KeyForNewAddress => {
                                text(locale, UiText::RewriteKeyForNewAddress).to_owned()
                            }
                        };
                        settings.set_provider_problem(message.into());
                        settings.set_provider_problem_for(row_id.clone().into());
                    }
                    return;
                }
            };

            let Some(secret) = secret else {
                save_provider_configuration(
                    &settings_weak,
                    &state,
                    &workers,
                    &row_id,
                    extra,
                    model,
                );
                return;
            };

            // The key stays in the draft until the worker confirms its write.
            let operation_id = RequestId::new();
            begin_provider_draft_save(&state, &row_id, operation_id);
            let display_name = row_display_name_localized(
                kind,
                &provider_id,
                active_locale(state.borrow().ui_locale),
            );
            state.borrow_mut().pending_credentials.insert(
                operation_id,
                PendingCredential {
                    operation_id,
                    row_id: row_id.clone(),
                    extra: extra.clone(),
                    model,
                    display_name,
                    forget: false,
                    sent: Instant::now(),
                },
            );
            sync_provider_draft_busy(&settings_weak, &state);

            let sent = send_credential(
                &workers,
                kind,
                operation_id,
                provider_id.clone(),
                extra,
                Some(secret),
            );
            if let Err(error) = sent {
                state.borrow_mut().pending_credentials.remove(&operation_id);
                cancel_provider_draft_save(&state, &row_id, operation_id);
                sync_provider_draft_busy(&settings_weak, &state);
                if let Some(settings) = settings_weak.upgrade() {
                    settings.set_provider_problem(
                        render(
                            active_locale(state.borrow().ui_locale),
                            UiText::ProviderKeySendFailed,
                            &[("error", &error.to_string())],
                        )
                        .into(),
                    );
                    settings.set_provider_problem_for(row_id.clone().into());
                }
                return;
            }

            // Deliberately not "stored": it is on its way. `settle_credential`
            // says what happened when the worker answers.
            set_indicator_status(
                &settings_weak,
                &render(
                    active_locale(state.borrow().ui_locale),
                    UiText::StoringProviderKey,
                    &[(
                        "provider",
                        &row_display_name_localized(
                            kind,
                            &provider_id,
                            active_locale(state.borrow().ui_locale),
                        ),
                    )],
                ),
            );
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        // Deleting a key stays its own command, asked for in place. It is the
        // only path that clears one, which is why an empty Save is refused
        // rather than quietly treated as a deletion.
        settings.on_forget_provider_key(move |row_id| {
            let row_id = row_id.to_string();
            if provider_credential_pending(&state.borrow(), &row_id) {
                return;
            }
            let Some((kind, provider_id)) = split_row_id(&row_id) else {
                return;
            };
            let provider_id = provider_id.to_owned();
            // A removal is a store operation too, and answered the same way,
            // so the row's key hint only disappears once it has actually gone.
            let operation_id = RequestId::new();
            let display_name = row_display_name_localized(
                kind,
                &provider_id,
                active_locale(state.borrow().ui_locale),
            );
            state.borrow_mut().pending_credentials.insert(
                operation_id,
                PendingCredential {
                    operation_id,
                    row_id: row_id.clone(),
                    extra: None,
                    model: None,
                    display_name,
                    forget: true,
                    sent: Instant::now(),
                },
            );
            sync_provider_draft_busy(&settings_weak, &state);
            let sent = send_credential(
                &workers,
                kind,
                operation_id,
                provider_id.clone(),
                None,
                None,
            );
            if sent.is_err() {
                state.borrow_mut().pending_credentials.remove(&operation_id);
                sync_provider_draft_busy(&settings_weak, &state);
            }
            match sent {
                Ok(()) => set_indicator_status(
                    &settings_weak,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::RemovingProviderKey,
                        &[(
                            "provider",
                            &row_display_name_localized(
                                kind,
                                &provider_id,
                                active_locale(state.borrow().ui_locale),
                            ),
                        )],
                    ),
                ),
                Err(error) => set_status_problem(
                    &settings_weak,
                    &render(
                        active_locale(state.borrow().ui_locale),
                        UiText::ProviderKeyRemoveFailed,
                        &[("error", &error.to_string())],
                    ),
                ),
            }
            sync_providers(&settings_weak, &state);
        });
    }
    {
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_copy_history(move |index| {
            let Some(transcript) = usize::try_from(index)
                .ok()
                .and_then(|index| state.borrow().history.get(index).cloned())
                .map(|entry| entry.transcript)
            else {
                return;
            };
            let _ = workers
                .input
                .send(&InputHostCommand::CopyTranscript { transcript });
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_dictation_language(move |value| {
            let Some(language) = DictationLanguage::from_code(&value) else {
                let locale = active_locale(state.borrow().ui_locale);
                set_status_problem(
                    &settings_weak,
                    text(locale, UiText::SpokenLanguageUnsupported),
                );
                return;
            };
            state.borrow_mut().dictation_language = language;
            let _ = workers
                .speech
                .send(&SpeechWorkerCommand::SetDictationLanguage { language });
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
            // The language can decide which service takes the recording.
            sync_providers(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_output_mode(move |value| {
            let wants_english = value == "english";
            let supports_translation = state.borrow().speech_translation_supported();
            // The menu shows this choice greyed with its reason attached, so
            // reaching here with it means the model changed underneath. Say so
            // rather than silently doing nothing.
            if wants_english && !supports_translation {
                set_status_problem(
                    &settings_weak,
                    text(
                        active_locale(state.borrow().ui_locale),
                        UiText::ModelCannotTranslate,
                    ),
                );
                return;
            }
            let output_mode = {
                let mut state = state.borrow_mut();
                state.output_mode = if wants_english {
                    SpeechOutputMode::TranslateToEnglish
                } else {
                    SpeechOutputMode::OriginalLanguage
                };
                state.output_mode
            };
            let _ = workers
                .speech
                .send(&SpeechWorkerCommand::SetOutputMode { output_mode });
            let _ = save_settings(&state.borrow());
            sync_output_change(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_insertion_mode(move |value| {
            let avoid_clipboard = value == "typed";
            state.borrow_mut().avoid_clipboard_insertion = avoid_clipboard;
            let _ = workers
                .input
                .send(&InputHostCommand::SetInsertionPolicy { avoid_clipboard });
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_release_mode(move |value| {
            let enabled = value == "fastest";
            state.borrow_mut().fast_release_previews = enabled;
            let _ = workers
                .speech
                .send(&SpeechWorkerCommand::SetFastReleasePreviews { enabled });
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_translation_enabled(move |enabled| {
            let mut bindings = state.borrow().hotkeys.clone();
            bindings.binding_mut(HotkeyAction::Translate).enabled = enabled;
            let _ = submit_hotkey_bindings(&settings_weak, &state, &workers, bindings);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_hotkey_enabled(move |index, enabled| {
            let Some(action) = hotkey_action_at(index) else {
                return;
            };
            if action == HotkeyAction::PauseResume {
                set_status_problem(
                    &settings_weak,
                    text(
                        active_locale(state.borrow().ui_locale),
                        UiText::PauseShortcutRequired,
                    ),
                );
                return;
            }
            let mut bindings = state.borrow().hotkeys.clone();
            bindings.binding_mut(action).enabled = enabled;
            let _ = submit_hotkey_bindings(&settings_weak, &state, &workers, bindings);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let hotkey_draft = Rc::clone(&hotkey_draft);
        settings.on_change_hotkey(move |index| {
            let Some(action) = hotkey_action_at(index) else {
                return;
            };
            if let Some(settings) = settings_weak.upgrade() {
                hotkey_draft.set(None);
                settings.set_hotkey_capture_index(index);
                settings.set_hotkey_capture_value("".into());
                settings.set_hotkey_capture_valid(false);
                let locale = active_locale(state.borrow().ui_locale);
                settings.set_hotkey_capture_label(
                    match action {
                        HotkeyAction::Dictate => text(locale, UiText::DictateAction),
                        HotkeyAction::InsertLast => text(locale, UiText::InsertLatestDictation),
                        HotkeyAction::CorrectLayout => text(locale, UiText::CorrectLayout),
                        HotkeyAction::Translate => text(locale, UiText::ActOnSelectionAction),
                        HotkeyAction::ScreenTranslate => text(locale, UiText::ScreenTranslation),
                        HotkeyAction::Rewrite => text(locale, UiText::RewriteAction),
                        HotkeyAction::PauseResume => text(locale, UiText::PauseResumeAction),
                    }
                    .into(),
                );
                sync_hotkey_capture_status(&settings_weak, &state, None);
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let hotkey_draft = Rc::clone(&hotkey_draft);
        settings.on_cancel_hotkey_capture(move || {
            if let Some(settings) = settings_weak.upgrade() {
                hotkey_draft.set(None);
                settings.set_hotkey_capture_index(-1);
                settings.set_hotkey_capture_label("".into());
                settings.set_hotkey_capture_value("".into());
                settings.set_hotkey_capture_valid(false);
            }
            sync_hotkey_capture_status(&settings_weak, &state, None);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let hotkey_draft = Rc::clone(&hotkey_draft);
        settings.on_save_hotkey_capture(move || {
            let Some((index, spec)) = hotkey_draft.get() else {
                return;
            };
            let Some(settings) = settings_weak.upgrade() else {
                return;
            };
            if settings.get_hotkey_capture_index() != index {
                return;
            }
            let Some(action) = hotkey_action_at(index) else {
                return;
            };
            let mut bindings = state.borrow().hotkeys.clone();
            bindings.binding_mut(action).spec = spec;
            if submit_hotkey_bindings(&settings_weak, &state, &workers, bindings) {
                // The editor remains visible while Windows owns the decision.
                // Acceptance closes it; rejection leaves it open with the
                // rejected chord and its reason.
                settings.set_hotkey_capture_valid(false);
            }
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_reset_hotkey(move |index| {
            let Some(action) = hotkey_action_at(index) else {
                return;
            };
            let mut bindings = state.borrow().hotkeys.clone();
            bindings.binding_mut(action).spec = HotkeyBindings::default().binding(action).spec;
            let _ = submit_hotkey_bindings(&settings_weak, &state, &workers, bindings);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let hotkey_draft = Rc::clone(&hotkey_draft);
        let handler = settings_window_event_handler(settings_weak, state, hotkey_draft);
        settings
            .window()
            .on_winit_window_event(move |_, event| handler(event));
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_recording_mode(move |value| {
            let tap_to_record = value == "tap";
            state.borrow_mut().tap_to_record = tap_to_record;
            let _ = workers
                .input
                .send(&InputHostCommand::SetRecordingMode { tap_to_record });
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_text_action_mode(move |value| {
            state.borrow_mut().text_action_mode = if value == "palette" {
                TextActionMode::AlwaysPalette
            } else {
                TextActionMode::Adaptive
            };
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_translation_delivery(move |value| {
            state.borrow_mut().translation_delivery = match value.as_str() {
                "replace" => TranslationDelivery::Replace,
                "copy" => TranslationDelivery::Copy,
                _ => TranslationDelivery::Preview,
            };
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_set_translation_warm(move |warm| {
            let selected = {
                let mut state = state.borrow_mut();
                state.translation_keep_warm = warm;
                state.selected_translation_model_id.clone()
            };
            if let Some(catalog_id) = selected {
                state.borrow_mut().translation_ready = false;
                let keep_warm = state.borrow().translation_keep_warm;
                let _ = crate::select_translation_model(&workers, &state, catalog_id, keep_warm);
            }
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let translation_previews = Rc::clone(translation_previews);
        let state = Rc::clone(state);
        // The stepper clamps before it asks, so a value out of range never
        // reaches here in the first place; the clamp is repeated because a
        // callback that trusts its caller is a callback waiting to be called
        // from somewhere else.
        settings.on_set_translation_blur(move |value| {
            let radius = value.clamp(0, MAX_TRANSLATION_BLUR_RADIUS as i32) as u32;
            state.borrow_mut().translation_blur_radius = radius;
            translation_previews.borrow_mut().set_blur_radius(radius);
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_translation_primary_language(move |value| {
            let Some(language) = TranslationLanguage::from_code(value.as_str()) else {
                return;
            };
            {
                let mut state = state.borrow_mut();
                let previous = state.translation_primary_language;
                state.translation_primary_language = language;
                if state.translation_secondary_language == language {
                    state.translation_secondary_language = previous;
                }
            }
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_translation_secondary_language(move |value| {
            let Some(language) = TranslationLanguage::from_code(value.as_str()) else {
                return;
            };
            {
                let mut state = state.borrow_mut();
                let previous = state.translation_secondary_language;
                state.translation_secondary_language = language;
                if state.translation_primary_language == language {
                    state.translation_primary_language = previous;
                }
            }
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_set_selection_english_to_russian(move |enabled| {
            state.borrow_mut().selection_english_to_russian = enabled;
            let _ = save_settings(&state.borrow());
            sync_action_settings(&settings_weak, &state);
        });
    }
}

/// Shows the settings window as a standard application window.
///
/// Slint gives a window its preferred size only when it is first shown before
/// the event loop runs. After a `--background` start (autostart) the window is
/// first shown from the tray or by a second launch, and it opened at its
/// minimum size, 520 × 420, with the page cut off. Its first showing gets the
/// preferred size of settings.slint; later ones keep what the user chose.
pub(crate) fn present_settings_window(
    settings: &SettingsWindow,
) -> Result<(), slint::PlatformError> {
    thread_local! {
        static SHOWN_BEFORE: Cell<bool> = const { Cell::new(false) };
    }
    if !SHOWN_BEFORE.replace(true) {
        settings
            .window()
            .set_size(slint::LogicalSize::new(1000.0, 720.0));
    }
    settings.show()?;
    configure_standard_app_window(settings, "Settings");
    settings.window().request_redraw();
    crate::visualizer::wake_animation();
    Ok(())
}

/// Hides a standard window and destroys its native window.
///
/// Slint 1.17 throttles redraws with a timer at the monitor's refresh rate
/// that runs until the window has drawn. A hidden window never draws, so once
/// a hidden window had something to redraw, that timer ran for good: after a
/// dictation updated the closed settings window (history, status), the
/// interface thread woke 200–270 times a second (every 5 ms on a 170 Hz
/// monitor). A destroyed window has nothing to redraw, and showing it again
/// creates it with the same size and position.
pub(crate) fn hide_releasing_native_window<T: ComponentHandle>(component: &T) {
    const DESTROY_ON_HIDE: &str = "SLINT_DESTROY_WINDOW_ON_HIDE";
    let previous = std::env::var_os(DESTROY_ON_HIDE);
    // SAFETY: the environment of a Windows process is synchronized by the
    // system, and Slint reads this variable only inside `hide()`, on this
    // thread.
    unsafe { std::env::set_var(DESTROY_ON_HIDE, "1") };
    let _ = component.hide();
    match previous {
        // SAFETY: as above.
        Some(value) => unsafe { std::env::set_var(DESTROY_ON_HIDE, value) },
        // SAFETY: as above.
        None => unsafe { std::env::remove_var(DESTROY_ON_HIDE) },
    }
}

/// Hides through [`hide_releasing_native_window`], after the event that asked
/// for it has been handled: the native window must not be destroyed while it
/// is still dispatching that event.
pub(crate) fn hide_releasing_native_window_later<T: ComponentHandle + 'static>(component: &T) {
    let weak = component.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(component) = weak.upgrade() {
            hide_releasing_native_window(&component);
        }
    });
}

/// The window's own close button hides it the same way.
pub(crate) fn release_native_window_on_close<T: ComponentHandle + 'static>(component: &T) {
    let weak = component.as_weak();
    component.window().on_close_requested(move || {
        if let Some(component) = weak.upgrade() {
            hide_releasing_native_window_later(&component);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}

pub(crate) fn wire_tray(
    tray: &AppTray,
    settings: &SettingsWindow,
    translator: &TranslatorWindow,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    {
        let settings = settings.as_weak();
        tray.on_open_settings(move || {
            if let Some(settings) = settings.upgrade() {
                let _ = present_settings_window(&settings);
            }
        });
    }
    {
        let translator = translator.as_weak();
        tray.on_open_translator(move || {
            if let Some(translator) = translator.upgrade() {
                let _ = translator.show();
                configure_standard_app_window(&translator, "Translator");
                translator.window().request_redraw();
            }
        });
    }
    {
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        tray.on_copy_last(move || {
            if let Some(transcript) = state.borrow().latest_transcript().cloned() {
                let _ = workers
                    .input
                    .send(&InputHostCommand::CopyTranscript { transcript });
            }
        });
    }
    {
        let workers = Rc::clone(workers);
        tray.on_quit_requested(move || {
            rust_app_core::diagnostics::log_line(
                "desktop lifecycle=exit_requested reason=tray_quit",
            );
            workers.shutdown();
            let _ = slint::quit_event_loop();
        });
    }
}

pub(crate) fn wire_chooser(
    chooser: &SelectionChooser,
    presenter: &OverlayPresenter,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    {
        let chooser_weak = chooser.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let presenter = presenter.clone();
        chooser.on_choose_candidate(move |index| {
            let pending = state.borrow_mut().pending_selection.take();
            let Some(pending) = pending else {
                return;
            };
            let Some(candidate) = usize::try_from(index)
                .ok()
                .and_then(|index| pending.candidates.get(index))
            else {
                return;
            };
            if let Some(chooser) = chooser_weak.upgrade() {
                chooser.set_prepared(false);
                presenter.retire(chooser.window(), "candidate_selected");
            }
            let _ = dispatch_or_defer_selection_replacement(
                &state,
                &workers,
                pending.request_id,
                pending.target,
                candidate.text.clone(),
                None,
            );
        });
    }
    {
        let chooser_weak = chooser.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let presenter = presenter.clone();
        chooser.on_cancel(move || {
            close_layout_chooser(&chooser_weak, &presenter, &state, &workers, "cancelled");
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn wire_action_palette(
    palette: &ActionPalette,
    palette_presenter: &OverlayPresenter,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    chooser: &SelectionChooser,
    chooser_presenter: &OverlayPresenter,
    settings: &SettingsWindow,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    {
        let palette_weak = palette.as_weak();
        let settings = settings.as_weak();
        let translation_previews = Rc::clone(translation_previews);
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let palette_presenter = palette_presenter.clone();
        palette.on_translate(move || {
            let pending = state.borrow_mut().pending_text_action.take();
            if let Some(palette) = palette_weak.upgrade() {
                palette.set_prepared(false);
                palette_presenter.retire(palette.window(), "translate_selected");
            }
            let Some(pending) = pending else {
                return;
            };
            let delivery = state.borrow().translation_delivery;
            begin_selection_translation(
                SelectionTranslationRequest {
                    request_id: pending.request_id,
                    target: pending.target,
                    text: pending.text,
                    delivery,
                    request_started_unix_ms: pending.request_started_unix_ms,
                    source_language: None,
                    target_language: None,
                },
                &settings,
                &translation_previews,
                &state,
                &workers,
            );
        });
    }
    {
        let palette_weak = palette.as_weak();
        let chooser = chooser.as_weak();
        let settings = settings.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let palette_presenter = palette_presenter.clone();
        let chooser_presenter = chooser_presenter.clone();
        palette.on_correct_layout(move || {
            let pending = state.borrow_mut().pending_text_action.take();
            if let Some(palette) = palette_weak.upgrade() {
                palette.set_prepared(false);
                palette_presenter.retire(palette.window(), "layout_selected");
            }
            let Some(pending) = pending else {
                return;
            };
            show_layout_chooser(
                pending.request_id,
                pending.target,
                pending.text,
                &settings,
                &chooser,
                &chooser_presenter,
                &state,
                &workers,
            );
        });
    }
    {
        let palette_weak = palette.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        let presenter = palette_presenter.clone();
        palette.on_cancel(move || {
            close_action_palette(&palette_weak, &presenter, &state, &workers, "cancelled");
        });
    }
}

pub(crate) fn wire_translator(
    translator: &TranslatorWindow,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    install_translator_keyboard_shortcut(translator);
    translator.on_download_model(|| {
        dispatch_runtime_event(RuntimeEvent::ConfirmQueuedModelInstall);
    });
    {
        let translator_weak = translator.as_weak();
        let state = Rc::clone(state);
        translator.on_source_edited(move || {
            let was_fixed = state.borrow_mut().translator_direction.source_edited();
            if was_fixed
                && let Some(translator) = translator_weak.upgrade()
                && translator.get_presentation_state() == 0
            {
                let locale = active_locale(state.borrow().ui_locale);
                translator.set_status_text(text(locale, UiText::DirectionDetectAgain).into());
            }
        });
    }
    {
        let translator_weak = translator.as_weak();
        let state = Rc::clone(state);
        translator.on_close_requested(move || {
            discard_matching_queued_model_translation(&state, QueuedModelMatch::Translator);
            if let Some(translator) = translator_weak.upgrade() {
                invalidate_translator_copy(&translator, &state);
                translator.set_model_offer_visible(false);
                translator.set_model_offer_action("".into());
                hide_releasing_native_window_later(&translator);
            }
        });
    }
    let translator_weak = translator.as_weak();
    let translator_state = Rc::clone(state);
    translator.window().on_close_requested(move || {
        if let Some(translator) = translator_weak.upgrade() {
            invalidate_translator_copy(&translator, &translator_state);
            hide_releasing_native_window_later(&translator);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    {
        let translator_weak = translator.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        translator.on_translate(move || {
            let Some(translator) = translator_weak.upgrade() else {
                return;
            };
            invalidate_translator_copy(&translator, &state);
            discard_matching_queued_model_translation(&state, QueuedModelMatch::Translator);
            // Ctrl+Enter restarts a running translation with the current
            // text. The request it replaces must not reset the window when
            // its cancellation arrives while this one is still working.
            let superseded = crate::supersede_translator_requests(&mut state.borrow_mut());
            for request_id in superseded {
                let _ = workers
                    .translation
                    .send(&TranslationWorkerCommand::Cancel { request_id });
            }
            translator.set_model_offer_visible(false);
            translator.set_model_offer_action("".into());
            let visible_source = translator.get_source_text();
            let source_text = visible_source.trim().to_owned();
            let locale = active_locale(state.borrow().ui_locale);
            if source_text.is_empty() {
                let message = text(locale, UiText::EnterTextToTranslate);
                translator.set_presentation_state(4);
                translator.set_notice_headline(message.into());
                translator.set_notice_detail("".into());
                translator.set_status_text(message.into());
                return;
            }
            let (
                selected_tier,
                selected_catalog_id,
                path_ready,
                waits_for_local,
                reload_on_next_use,
                keep_warm,
            ) = {
                let state = state.borrow();
                (
                    state.selected_translation_tier,
                    state.selected_translation_model_id.clone(),
                    state.translation_path_can_start(),
                    state.translation_waits_for_local(),
                    state.translation_reload_on_next_use,
                    state.translation_keep_warm,
                )
            };
            if !(path_ready
                || selected_tier.is_some() && waits_for_local && selected_catalog_id.is_some())
            {
                let message = text(locale, UiText::NoTranslationProviderReady);
                translator.set_presentation_state(4);
                translator.set_notice_headline(message.into());
                translator.set_notice_detail("".into());
                translator.set_status_text(message.into());
                return;
            }
            let request_id = RequestId::new();
            let (source_language, target_language) = state
                .borrow_mut()
                .translator_direction
                .submit(request_id, visible_source.as_str())
                .unzip();
            let language_policy = TranslationLanguagePolicy {
                primary: state.borrow().translation_primary_language,
                secondary: state.borrow().translation_secondary_language,
            };
            let pending = PendingTranslation {
                origin: TranslationOrigin::Translator,
                source_text,
                source_language,
                target_language,
                language_policy,
                started: Instant::now(),
                request_started_unix_ms: unix_ms(),
                first_partial_shown: false,
                stable_paragraphs: None,
            };
            if let Some(catalog_id) = selected_catalog_id.filter(|_| !path_ready) {
                let wait_budget = state.borrow().translation_model_wait_budget();
                state.borrow_mut().queued_model_translation = Some(QueuedModelTranslation {
                    catalog_id: catalog_id.clone(),
                    request_id,
                    model_wait_deadline: Some(pending.started + wait_budget),
                    pending,
                });
                if reload_on_next_use
                    && let Err(error) =
                        crate::select_translation_model(&workers, &state, catalog_id, keep_warm)
                {
                    state.borrow_mut().queued_model_translation = None;
                    let message = render(
                        locale,
                        UiText::CouldNotStartTranslation,
                        &[("error", &error.to_string())],
                    );
                    translator.set_presentation_state(4);
                    translator.set_notice_headline(message.clone().into());
                    translator.set_notice_detail("".into());
                    translator.set_status_text(message.into());
                    return;
                }
                let message = text(locale, UiText::LocalTranslationLoading);
                translator.set_processing(true);
                translator.set_presentation_state(1);
                translator.set_notice_headline("".into());
                translator.set_notice_detail("".into());
                translator.set_status_text(message.into());
                return;
            }
            let command = crate::pending_translation_command(request_id, &pending);
            state
                .borrow_mut()
                .pending_translations
                .insert(request_id, pending);
            translator.set_processing(true);
            translator.set_presentation_state(1);
            translator.set_result_text("".into());
            translator.set_notice_headline("".into());
            translator.set_notice_detail("".into());
            translator.set_status_text(text(locale, UiText::TranslatingNow).into());
            if let Err(error) = workers.translation.send(&command) {
                state.borrow_mut().pending_translations.remove(&request_id);
                translator.set_processing(false);
                let message = render(
                    locale,
                    UiText::CouldNotTranslate,
                    &[("error", &error.to_string())],
                );
                translator.set_presentation_state(4);
                translator.set_notice_headline(message.clone().into());
                translator.set_notice_detail("".into());
                translator.set_status_text(message.into());
            }
        });
    }
    {
        let translator_weak = translator.as_weak();
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        translator.on_copy_result(move || {
            let Some(translator) = translator_weak
                .upgrade()
                .filter(|window| !window.get_processing())
            else {
                return;
            };
            let displayed = translator.get_result_text();
            let request_id = state.borrow_mut().translator_copy.start(displayed.as_str());
            let Some(request_id) = request_id else {
                return;
            };
            translator.set_copy_state(CopyFeedback::Pending as i32);
            if let Err(error) = workers.input.send(&InputHostCommand::CopyText {
                request_id,
                text: displayed.to_string(),
            }) {
                rust_app_core::diagnostics::log_line(&format!(
                    "translator_copy request={request_id} dispatch=failed error={error}"
                ));
                finish_translator_copy(Some(&translator), &state, request_id, false);
            }
        });
    }
    {
        let translator_weak = translator.as_weak();
        let state = Rc::clone(state);
        translator.on_swap_text(move || {
            if let Some(translator) = translator_weak.upgrade() {
                invalidate_translator_copy(&translator, &state);
                let source = translator.get_source_text();
                let result = translator.get_result_text();
                let direction = state
                    .borrow_mut()
                    .translator_direction
                    .swap(source.as_str(), result.as_str());
                translator.set_source_text(result);
                translator.set_result_text(source);
                let locale = active_locale(state.borrow().ui_locale);
                translator.set_presentation_state(0);
                translator.set_notice_headline("".into());
                translator.set_notice_detail("".into());
                let status = match direction {
                    Some((from, to)) => format!(
                        "{} → {}",
                        from.code().to_ascii_uppercase(),
                        to.code().to_ascii_uppercase()
                    ),
                    None => text(locale, UiText::DirectionDetectAgain).to_owned(),
                };
                translator.set_status_text(status.into());
            }
        });
    }
}

pub(crate) fn invalidate_translator_copy(translator: &TranslatorWindow, state: &RefCell<AppState>) {
    state.borrow_mut().translator_copy.invalidate();
    translator.set_copy_state(CopyFeedback::Idle as i32);
}

pub(crate) fn finish_translator_copy(
    translator: Option<&TranslatorWindow>,
    state: &RefCell<AppState>,
    request_id: RequestId,
    copied: bool,
) -> bool {
    let displayed = translator_copy_text(translator);
    let receipt = state.borrow_mut().translator_copy.receive(
        request_id,
        displayed.as_ref().map(SharedString::as_str),
        copied,
    );
    match receipt {
        CopyReceipt::Unrelated => false,
        CopyReceipt::Superseded => true,
        CopyReceipt::Current(feedback) => {
            if let Some(translator) = translator {
                translator.set_copy_state(feedback as i32);
            }
            true
        }
    }
}

pub(crate) fn fail_translator_copy_on_worker_exit(
    translator: Option<&TranslatorWindow>,
    state: &RefCell<AppState>,
) {
    let displayed = translator_copy_text(translator);
    let feedback = state
        .borrow_mut()
        .translator_copy
        .worker_stopped(displayed.as_ref().map(SharedString::as_str));
    if let Some((translator, feedback)) = translator.zip(feedback) {
        translator.set_copy_state(feedback as i32);
    }
}

fn translator_copy_text(translator: Option<&TranslatorWindow>) -> Option<SharedString> {
    translator
        .filter(|window| !window.get_processing())
        .map(TranslatorWindow::get_result_text)
}

pub(crate) fn install_translator_keyboard_shortcut(translator: &TranslatorWindow) {
    let translator = translator.as_weak();
    let modifiers = Rc::new(Cell::new(ModifiersState::default()));
    let modifiers_for_event = Rc::clone(&modifiers);
    translator
        .upgrade()
        .expect("translator exists while its shortcut is installed")
        .window()
        .on_winit_window_event(move |_, event| {
            if let WindowEvent::ModifiersChanged(next) = event {
                modifiers_for_event.set(next.state());
                return EventResult::Propagate;
            }
            let WindowEvent::KeyboardInput { event, .. } = event else {
                return EventResult::Propagate;
            };
            let PhysicalKey::Code(code) = event.physical_key else {
                return EventResult::Propagate;
            };
            if !translator_submit_shortcut(
                modifiers_for_event.get(),
                code,
                event.state,
                event.repeat,
            ) {
                return EventResult::Propagate;
            }
            if let Some(translator) = translator.upgrade() {
                translator.invoke_submit_shortcut();
            }
            EventResult::PreventDefault
        });
}

fn translator_submit_shortcut(
    modifiers: ModifiersState,
    code: KeyCode,
    state: ElementState,
    repeat: bool,
) -> bool {
    state == ElementState::Pressed
        && !repeat
        && modifiers.control_key()
        && matches!(code, KeyCode::Enter | KeyCode::NumpadEnter)
}

#[cfg(test)]
mod translator_shortcut_tests {
    use slint::winit_030::winit::{
        event::ElementState,
        keyboard::{KeyCode, ModifiersState},
    };

    use super::translator_submit_shortcut;

    #[test]
    fn ctrl_enter_is_a_single_non_repeating_window_command() {
        for code in [KeyCode::Enter, KeyCode::NumpadEnter] {
            assert!(translator_submit_shortcut(
                ModifiersState::CONTROL,
                code,
                ElementState::Pressed,
                false,
            ));
        }
        assert!(!translator_submit_shortcut(
            ModifiersState::empty(),
            KeyCode::Enter,
            ElementState::Pressed,
            false,
        ));
        assert!(!translator_submit_shortcut(
            ModifiersState::CONTROL,
            KeyCode::Enter,
            ElementState::Released,
            false,
        ));
        assert!(!translator_submit_shortcut(
            ModifiersState::CONTROL,
            KeyCode::Enter,
            ElementState::Pressed,
            true,
        ));
    }
}

pub(crate) fn precreate_action_windows(
    chooser: &SelectionChooser,
    chooser_presenter: &OverlayPresenter,
    palette: &ActionPalette,
    palette_presenter: &OverlayPresenter,
) {
    chooser.set_prepared(false);
    chooser
        .window()
        .set_position(PhysicalPosition::new(-32_000, -32_000));
    if chooser.show().is_ok() {
        let chooser = chooser.as_weak();
        let presenter = chooser_presenter.clone();
        let _ = slint::spawn_local(async move {
            if let Some(chooser) = chooser.upgrade() {
                let attached = chooser
                    .window()
                    .winit_window()
                    .await
                    .ok()
                    .as_deref()
                    .and_then(native_window_handle)
                    .is_some_and(|handle| {
                        rust_platform_windows::prepare_action_window(handle)
                            .and_then(|()| presenter.attach(handle))
                            .is_ok()
                    });
                if !attached {
                    rust_app_core::diagnostics::log_line(
                        "selection_chooser_overlay transition=failed stage=attach",
                    );
                }
            }
        });
    }

    palette.set_prepared(false);
    palette
        .window()
        .set_position(PhysicalPosition::new(-32_000, -32_000));
    if palette.show().is_ok() {
        let palette = palette.as_weak();
        let presenter = palette_presenter.clone();
        let _ = slint::spawn_local(async move {
            if let Some(palette) = palette.upgrade() {
                let attached = palette
                    .window()
                    .winit_window()
                    .await
                    .ok()
                    .as_deref()
                    .and_then(native_window_handle)
                    .is_some_and(|handle| {
                        rust_platform_windows::prepare_action_window(handle)
                            .and_then(|()| presenter.attach(handle))
                            .is_ok()
                    });
                if !attached {
                    rust_app_core::diagnostics::log_line(
                        "action_palette_overlay transition=failed stage=attach",
                    );
                }
            }
        });
    }
}

#[cfg(test)]
mod hotkey_capture_tests {
    use rust_protocol::{HotkeyAction, HotkeyRejection, SpeechOutputMode};
    use slint::winit_030::winit::keyboard::KeyCode;

    use crate::{
        AppState, SavedSettings, SpeechBackend, localization::UiLocale, settings_projection::tone,
    };

    use super::{
        effective_hotkey_bindings, hotkey_action_at, hotkey_rows, hotkeys_summary,
        virtual_key_for_code, visible_hotkey_actions,
    };

    #[test]
    fn every_hotkey_row_has_a_stable_typed_action() {
        assert_eq!(hotkey_action_at(0), Some(HotkeyAction::Dictate));
        assert_eq!(hotkey_action_at(1), Some(HotkeyAction::InsertLast));
        assert_eq!(hotkey_action_at(2), Some(HotkeyAction::CorrectLayout));
        assert_eq!(hotkey_action_at(3), Some(HotkeyAction::Translate));
        assert_eq!(hotkey_action_at(4), Some(HotkeyAction::ScreenTranslate));
        assert_eq!(hotkey_action_at(5), Some(HotkeyAction::Rewrite));
        assert_eq!(hotkey_action_at(6), Some(HotkeyAction::PauseResume));
        assert_eq!(hotkey_action_at(7), None);
        assert!(visible_hotkey_actions().contains(&HotkeyAction::ScreenTranslate));
    }

    #[test]
    fn ordinary_build_can_register_the_screen_translation_hotkey() {
        let mut bindings = rust_protocol::HotkeyBindings::default();
        bindings.screen_translate.enabled = true;

        let effective = effective_hotkey_bindings(bindings);

        assert!(effective.screen_translate.enabled);
    }

    #[test]
    fn physical_capture_uses_windows_virtual_keys_not_localized_text() {
        assert_eq!(virtual_key_for_code(KeyCode::KeyA), Some(u16::from(b'A')));
        assert_eq!(virtual_key_for_code(KeyCode::Digit7), Some(u16::from(b'7')));
        assert_eq!(virtual_key_for_code(KeyCode::Space), Some(0x20));
        assert_eq!(virtual_key_for_code(KeyCode::F12), Some(0x7B));
        assert_eq!(virtual_key_for_code(KeyCode::AudioVolumeUp), None);
    }

    #[test]
    fn a_windows_registration_failure_is_visible_on_the_rejected_row() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.ui_locale = UiLocale::English;
        state.hotkey_errors.insert(
            HotkeyAction::PauseResume,
            HotkeyRejection::RegistrationFailed,
        );
        // Windows refused the chord at start-up; the user's choice is intact.
        state.registered_hotkeys.pause_resume.enabled = false;

        let rows = hotkey_rows(&state);
        let pause_index = visible_hotkey_actions()
            .iter()
            .position(|action| *action == HotkeyAction::PauseResume)
            .unwrap();
        let row = &rows[pause_index];
        assert_eq!(row.tone, tone::REFUSED);
        assert_eq!(row.state, "Unavailable");
        assert_eq!(row.detail, "Shortcut already in use. Choose another.");
        assert!(row.enabled, "the chosen chord stays chosen");
        assert!(row.locked_reason.is_empty());
        assert_eq!(
            hotkeys_summary(&state),
            format!("Shortcuts active: 5 of {}", visible_hotkey_actions().len())
        );
    }

    #[test]
    fn a_failed_replacement_keeps_the_previous_live_shortcut_truthful() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.ui_locale = UiLocale::English;
        state.hotkey_errors.insert(
            HotkeyAction::CorrectLayout,
            HotkeyRejection::RegistrationFailed,
        );

        let row = &hotkey_rows(&state)[2];
        assert_eq!(row.tone, tone::WORKING);
        assert_eq!(row.state, "Previous shortcut kept");
        assert_eq!(
            row.detail,
            "That shortcut is already in use. The previous shortcut still works."
        );
        assert!(row.enabled);
        assert_eq!(
            hotkeys_summary(&state),
            format!("Shortcuts active: 6 of {}", visible_hotkey_actions().len())
        );
    }

    #[test]
    fn pause_resume_keeps_its_action_name_in_a_localized_row() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.ui_locale = UiLocale::Russian;

        let pause_index = visible_hotkey_actions()
            .iter()
            .position(|action| *action == HotkeyAction::PauseResume)
            .unwrap();
        let row = &hotkey_rows(&state)[pause_index];
        assert_eq!(row.name, "Пауза/возобновление");
        assert_eq!(row.detail, "Всегда доступно");
    }
}

#[cfg(test)]
mod overview_lifecycle_tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };

    use i_slint_backend_testing::ElementHandle;
    use rust_protocol::{ModelSummary, SpeechOutputMode, TranscriptionProviderStatus};
    use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model};

    use crate::{
        AppState, SavedSettings, SettingsWindow, SpeechBackend, localization::UiLocale,
        settings_projection::Download,
    };

    fn fixture() -> (SettingsWindow, AppState) {
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let settings = SettingsWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let mut state = AppState::new(
            "whisper-large-v3-turbo".into(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.ui_locale = UiLocale::English;
        state.models.push(ModelSummary {
            catalog_id: state.selected_model_id.clone(),
            display_name: "Whisper".into(),
            description: String::new(),
            size_bytes: 100,
            installed: false,
            selected: true,
            recommended: true,
            supports_speech_translation: true,
        });
        (settings, state)
    }

    #[test]
    fn model_cancel_click_survives_download_progress_between_press_and_release() {
        use slint::platform::{PointerEventButton, WindowEvent};

        let (settings, mut app) = fixture();
        app.downloads.insert(
            app.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        let state = Rc::new(RefCell::new(app));
        super::sync_models(&settings.as_weak(), &state);
        let cancelled = Rc::new(RefCell::new(Vec::new()));
        let requests = Rc::clone(&cancelled);
        settings.on_cancel_model_install(move |id| requests.borrow_mut().push(id.to_string()));
        settings.set_active_page(3);
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 720.0));
        settings.window().take_snapshot().unwrap();

        let cancel = ElementHandle::find_by_accessible_label(&settings, "Cancel")
            .next()
            .expect("the downloading row exposes Cancel");
        let at = cancel.absolute_position();
        let size = cancel.size();
        let position = LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        let press = || {
            settings
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            settings
                .window()
                .dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        let release = || {
            settings
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        // First prove the rendered hit target and normal click work.
        press();
        release();
        assert_eq!(&*cancelled.borrow(), &["whisper-large-v3-turbo"]);
        cancelled.borrow_mut().clear();

        press();
        state
            .borrow_mut()
            .downloads
            .get_mut("whisper-large-v3-turbo")
            .unwrap()
            .downloaded_bytes = 36;
        // This is the production update used for each worker progress event.
        // A frame between down/up materializes any replaced ListView delegates.
        super::sync_models(&settings.as_weak(), &state);
        settings.window().take_snapshot().unwrap();
        release();
        assert_eq!(
            &*cancelled.borrow(),
            &["whisper-large-v3-turbo"],
            "progress must not discard the pressed Cancel delegate"
        );
        assert!(cancel.is_valid(), "the same accessible button must survive");
    }

    #[test]
    fn releasing_cancel_after_terminal_update_never_installs_or_selects_the_model() {
        use slint::platform::{PointerEventButton, WindowEvent};

        let (settings, mut app) = fixture();
        app.models[0].selected = false;
        let mut selected = app.models[0].clone();
        selected.catalog_id = "other-selected-model".into();
        selected.selected = true;
        selected.installed = true;
        app.selected_model_id.clone_from(&selected.catalog_id);
        app.models.push(selected);
        app.speech_ready = true;
        let state = Rc::new(RefCell::new(app));
        let chosen = Rc::new(RefCell::new(Vec::new()));
        let requests = Rc::clone(&chosen);
        settings.on_choose_model(move |id| requests.borrow_mut().push(id.to_string()));
        let cancelled = Rc::new(Cell::new(0));
        let requests = Rc::clone(&cancelled);
        settings.on_cancel_model_install(move |_| requests.set(requests.get() + 1));
        settings.set_active_page(3);
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 720.0));

        let center = |label| {
            let button = ElementHandle::find_by_accessible_label(&settings, label)
                .next()
                .expect("the model action is rendered");
            let at = button.absolute_position();
            let size = button.size();
            LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0)
        };
        let press = |position| {
            settings
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            settings
                .window()
                .dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        let release = |position| {
            settings
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
        };

        for installed in [false, true] {
            {
                let mut app = state.borrow_mut();
                app.models[0].installed = false;
                app.downloads.insert(
                    "whisper-large-v3-turbo".into(),
                    Download {
                        downloaded_bytes: 35,
                        total_bytes: 100,
                    },
                );
            }
            super::sync_models(&settings.as_weak(), &state);
            settings.window().take_snapshot().unwrap();
            let position = center("Cancel");
            press(position);
            // Failure exposes Install; completion exposes Use on this
            // nonselected model. Neither is the action the user pressed.
            state.borrow_mut().downloads.clear();
            state.borrow_mut().models[0].installed = installed;
            super::sync_models(&settings.as_weak(), &state);
            settings.window().take_snapshot().unwrap();
            release(position);
            assert!(
                chosen.borrow().is_empty(),
                "releasing Cancel must not invoke the new Install/Use action"
            );
            assert_eq!(cancelled.get(), 0);

            let new_action = center(if installed { "Use" } else { "Install" });
            press(new_action);
            release(new_action);
            assert_eq!(&*chosen.borrow(), &["whisper-large-v3-turbo"]);
            chosen.borrow_mut().clear();
        }
    }

    #[test]
    fn selected_model_cancel_restores_install_and_routes_retry_to_same_model() {
        use slint::platform::{PointerEventButton, WindowEvent};

        let (settings, mut app) = fixture();
        app.downloads.insert(
            app.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        let state = Rc::new(RefCell::new(app));
        let chosen = Rc::new(RefCell::new(Vec::new()));
        let requests = Rc::clone(&chosen);
        settings.on_choose_model(move |id| requests.borrow_mut().push(id.to_string()));
        let cancelled = Rc::new(RefCell::new(Vec::new()));
        let requests = Rc::clone(&cancelled);
        let cancel_state = Rc::clone(&state);
        let weak = settings.as_weak();
        settings.on_cancel_model_install(move |id| {
            requests.borrow_mut().push(id.to_string());
            // Project the same local state change as the production Cancel
            // callback; the fixture deliberately does not spawn a worker.
            cancel_state.borrow_mut().downloads.remove(id.as_str());
            super::sync_models(&weak, &cancel_state);
        });
        super::sync_models(&settings.as_weak(), &state);
        settings.set_active_page(3);
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 720.0));
        settings.window().take_snapshot().unwrap();

        let click = |label| {
            let button = ElementHandle::find_by_accessible_label(&settings, label)
                .next()
                .expect("the selected model must expose its current action");
            let at = button.absolute_position();
            let size = button.size();
            let position = LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
            settings
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            settings
                .window()
                .dispatch_event(WindowEvent::PointerPressed {
                    position,
                    button: PointerEventButton::Left,
                });
            settings
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        click("Cancel");
        assert_eq!(&*cancelled.borrow(), &["whisper-large-v3-turbo"]);
        assert!(chosen.borrow().is_empty());
        settings.window().take_snapshot().unwrap();
        assert_eq!(
            settings.get_model_rows().row_data(0).unwrap().action_key,
            "install"
        );
        assert!(state.borrow().models[0].selected);
        click("Install");
        assert_eq!(&*chosen.borrow(), &["whisper-large-v3-turbo"]);
        assert_eq!(cancelled.borrow().len(), 1);
    }

    #[test]
    fn model_rows_keep_identity_for_progress_and_reset_for_catalog_or_action_changes() {
        let (settings, mut app) = fixture();
        app.downloads.insert(
            "whisper-large-v3-turbo".into(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        let state = Rc::new(RefCell::new(app));
        super::sync_models(&settings.as_weak(), &state);
        let original = settings.get_model_rows();
        state
            .borrow_mut()
            .downloads
            .get_mut("whisper-large-v3-turbo")
            .unwrap()
            .downloaded_bytes = 36;
        super::sync_models(&settings.as_weak(), &state);
        assert!(original == settings.get_model_rows());
        assert_eq!(original.row_data(0).unwrap().action_key, "cancel");
        assert_eq!(original.row_data(0).unwrap().state, "36 %");

        state.borrow_mut().models[0].installed = true;
        super::sync_models(&settings.as_weak(), &state);
        let installed = settings.get_model_rows();
        assert!(original != installed);
        assert_ne!(installed.row_data(0).unwrap().action_key, "cancel");
        state.borrow_mut().models[0].display_name = "Updated name".into();
        super::sync_models(&settings.as_weak(), &state);
        assert!(installed == settings.get_model_rows());
        assert_eq!(installed.row_data(0).unwrap().title, "Updated name");

        let mut second = state.borrow().models[0].clone();
        second.catalog_id = "second-model".into();
        second.selected = false;
        state.borrow_mut().models.push(second);
        super::sync_models(&settings.as_weak(), &state);
        let extended = settings.get_model_rows();
        assert!(installed != extended);
        assert_eq!(extended.row_count(), 2);
        assert_eq!(extended.row_data(1).unwrap().catalog_id, "second-model");

        state.borrow_mut().models.reverse();
        super::sync_models(&settings.as_weak(), &state);
        let reordered = settings.get_model_rows();
        assert!(extended != reordered);
        assert_eq!(reordered.row_data(0).unwrap().catalog_id, "second-model");
        assert_eq!(
            reordered.row_data(1).unwrap().catalog_id,
            "whisper-large-v3-turbo"
        );
    }

    #[test]
    fn overview_download_progress_replaces_missing_and_action_only_opens_models() {
        let (settings, mut state) = fixture();
        state.downloads.insert(
            state.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        super::sync_overview(&settings, &state);
        assert_eq!(
            settings.get_overview_statement(),
            "Downloading speech model"
        );
        assert_eq!(settings.get_overview_sub(), "Whisper · 35% downloaded");
        assert_eq!(settings.get_overview_note_action(), "View download");

        let install_requests = Rc::new(Cell::new(0));
        let requested = Rc::clone(&install_requests);
        settings.on_choose_model(move |_| requested.set(requested.get() + 1));
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 720.0));
        settings.window().take_snapshot().unwrap();
        ElementHandle::find_by_accessible_label(&settings, "View download")
            .next()
            .unwrap()
            .invoke_accessible_default_action();
        i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        assert_eq!(settings.get_active_page(), 3);
        assert_eq!(install_requests.get(), 0);
    }

    #[test]
    fn overview_complete_bytes_wait_for_install_and_model_readiness() {
        let (settings, mut state) = fixture();
        state.downloads.insert(
            state.selected_model_id.clone(),
            Download {
                downloaded_bytes: 100,
                total_bytes: 100,
            },
        );
        super::sync_overview(&settings, &state);
        assert_eq!(
            settings.get_overview_statement(),
            "Checking and installing speech model"
        );
        assert_eq!(settings.get_overview_note_action(), "View download");

        // A stale final progress event cannot keep an installed model downloading.
        state.models[0].installed = true;
        super::sync_overview(&settings, &state);
        assert_eq!(settings.get_overview_statement(), "Starting up");
        assert_eq!(
            settings.get_overview_sub(),
            "Whisper · Preparing the installed speech model."
        );
        assert_ne!(settings.get_overview_note_action(), "View download");

        state.speech_ready = true;
        state.speech_loaded_model_id = Some(state.selected_model_id.clone());
        super::sync_overview(&settings, &state);
        assert_eq!(settings.get_overview_statement(), "Ready");
    }

    #[test]
    fn overview_cleared_download_returns_to_missing_for_the_selected_model_only() {
        let (settings, mut state) = fixture();
        let mut other = state.models[0].clone();
        other.catalog_id = "another-model".into();
        other.installed = true;
        other.selected = false;
        state.models.push(other);
        state.downloads.insert(
            state.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        super::sync_overview(&settings, &state);
        state.downloads.remove(&state.selected_model_id);
        // This checks projection after its owner clears the entry, not worker
        // terminal-event handling; the failure/cancel reason lives in the footer.
        super::sync_overview(&settings, &state);
        assert_eq!(
            settings.get_overview_statement(),
            "The selected speech model is not installed."
        );
        assert_eq!(settings.get_overview_note_action(), "Install");
        assert!(!settings.get_overview_sub().contains("35%"));
    }

    #[test]
    fn overview_unknown_download_size_has_no_invented_percentage() {
        let (settings, mut state) = fixture();
        state.downloads.insert(
            state.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 0,
            },
        );
        super::sync_overview(&settings, &state);
        assert_eq!(
            settings.get_overview_statement(),
            "Downloading speech model"
        );
        assert_eq!(
            settings.get_overview_sub(),
            "Whisper · Download size is not available yet."
        );
        assert!(!settings.get_overview_note().contains('%'));
        assert_eq!(settings.get_overview_note_action(), "View download");
    }

    #[test]
    fn overview_cloud_ready_remains_ready_while_local_download_is_in_the_note() {
        let (settings, mut state) = fixture();
        state.speech_worker_ready = true;
        state
            .transcription_providers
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
        state.downloads.insert(
            state.selected_model_id.clone(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        super::sync_overview(&settings, &state);
        assert_eq!(settings.get_overview_statement(), "Ready");
        assert!(
            settings.get_overview_sub().starts_with("Groq"),
            "a recording that goes to Groq is not local speech: {}",
            settings.get_overview_sub()
        );
        assert!(settings.get_overview_note().contains("35%"));
        assert_eq!(settings.get_overview_note_action(), "View download");
    }

    #[test]
    fn the_pages_name_the_service_that_can_do_what_a_recording_asks_for() {
        let (settings, mut state) = fixture();
        state.speech_worker_ready = true;
        state.speech_ready = true;
        let chain = ["azure", "groq", "local"];
        state.transcription_chain = chain
            .map(|id| rust_protocol::TranscriptionProviderEntry {
                id: id.into(),
                enabled: true,
                endpoint: None,
                model: None,
                account: None,
            })
            .into();
        state.transcription_providers = (0..)
            .zip(chain)
            .map(|(position, id)| TranscriptionProviderStatus {
                id: id.into(),
                position,
                enabled: true,
                available: true,
                detail: String::new(),
                has_credential: id != "local",
                credential_hint: None,
                ..TranscriptionProviderStatus::default()
            })
            .collect();
        let named = |state: &AppState| {
            super::sync_overview(&settings, state);
            (
                settings.get_overview_sub().to_string(),
                settings.get_provider_claim().to_string(),
                super::speech_working_words(state),
            )
        };
        let cloud = "Recognizing speech…";

        // Azure has to be told the language, and it only transcribes.
        state.dictation_language = rust_protocol::DictationLanguage::from_code("ru").unwrap();
        let (sub, claim, working) = named(&state);
        assert!(sub.contains("Azure") && claim.contains("Azure") && working == cloud);
        state.dictation_language = rust_protocol::DictationLanguage::Auto;
        let (sub, claim, working) = named(&state);
        assert!(sub.contains("Groq") && claim.contains("Groq") && working == cloud);
        state.dictation_language = rust_protocol::DictationLanguage::from_code("ru").unwrap();
        state.output_mode = SpeechOutputMode::TranslateToEnglish;
        let (sub, claim, working) = named(&state);
        assert!(sub.contains("Groq") && claim.contains("Groq") && working == cloud);

        // A key that the service refused is not tried again.
        state.output_mode = SpeechOutputMode::OriginalLanguage;
        state.transcription_providers[0].available = false;
        state.transcription_providers[0].detail = "Key refused: 401".into();
        let (sub, claim, _) = named(&state);
        assert!(sub.contains("Groq") && claim.contains("Groq"));
        state.transcription_providers[0].available = true;
        state.transcription_providers[0].detail = String::new();
        state.output_mode = SpeechOutputMode::TranslateToEnglish;

        // Without Groq the recording stays here, and nothing says otherwise.
        state.transcription_chain[1].enabled = false;
        state.transcription_providers[1].enabled = false;
        let (_, claim, working) = named(&state);
        assert!(!settings.get_audio_leaves_device(), "{claim}");
        assert_eq!(working, "Processing locally…");

        // When no service can do it, the list is shown as it stands.
        state.transcription_chain[2].enabled = false;
        state.transcription_providers[2].enabled = false;
        assert!(named(&state).1.contains("Azure"));
    }

    #[test]
    fn overview_russian_progress_and_installing_fit_the_default_window() {
        let (settings, mut state) = fixture();
        state.ui_locale = UiLocale::Russian;
        slint::select_bundled_translation("ru").unwrap();
        state.models[0].display_name = "Whisper Large V3 Turbo".into();
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 720.0));
        for downloaded_bytes in [35, 100] {
            state.downloads.insert(
                state.selected_model_id.clone(),
                Download {
                    downloaded_bytes,
                    total_bytes: 100,
                },
            );
            super::sync_overview(&settings, &state);
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(200));
            let shot = settings.window().take_snapshot().unwrap();
            for label in [settings.get_overview_statement(), "Открыть загрузку".into()]
            {
                let element = ElementHandle::find_by_accessible_label(&settings, &label)
                    .next()
                    .unwrap();
                let at = element.absolute_position();
                let size = element.size();
                assert!(
                    at.x >= 0.0 && at.x + size.width <= 1000.0,
                    "{label}: horizontal clipping at {at:?}, {size:?}"
                );
                assert!(
                    at.y >= 74.0 && at.y + size.height < 628.0,
                    "{label}: outside workspace at {at:?}, {size:?}"
                );
            }
            if let Some(directory) = std::env::var_os("SAYFLEX_OVERVIEW_RENDER_OUTPUT") {
                let directory = std::path::PathBuf::from(directory);
                std::fs::create_dir_all(&directory).unwrap();
                let mut encoder = png::Encoder::new(
                    std::io::BufWriter::new(
                        std::fs::File::create(
                            directory.join(format!("overview-ru-{downloaded_bytes}.png")),
                        )
                        .unwrap(),
                    ),
                    shot.width(),
                    shot.height(),
                );
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(shot.as_bytes())
                    .unwrap();
            }
        }
    }
}

#[cfg(test)]
mod status_refresh_tests {
    use rust_protocol::{HotkeyRejection, SpeechOutputMode};

    use crate::{
        AppState, SavedSettings, SpeechBackend, localization::UiLocale,
        settings_projection::Download,
    };

    use super::{can_refresh_idle_status, hotkey_rejection_global_message};

    #[test]
    fn idle_footer_distinguishes_missing_model_from_download_and_warmup() {
        use std::{cell::RefCell, rc::Rc};

        use rust_protocol::ModelSummary;
        use slint::ComponentHandle;

        i_slint_backend_testing::init_no_event_loop();
        let settings = crate::SettingsWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState::new(
            "whisper-large-v3-turbo".into(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        )));
        {
            let mut app = state.borrow_mut();
            app.ui_locale = UiLocale::English;
            app.input_ready = true;
            let catalog_id = app.selected_model_id.clone();
            app.models.push(ModelSummary {
                catalog_id,
                display_name: "Whisper".into(),
                description: String::new(),
                size_bytes: 100,
                installed: false,
                selected: true,
                recommended: true,
                supports_speech_translation: true,
            });
        }
        settings.set_runtime_status("Preparing model".into());
        super::sync_idle_status(&settings.as_weak(), &state);
        assert_eq!(settings.get_runtime_status(), "Not ready");
        assert_eq!(
            settings.get_indicator_status(),
            "The selected speech model is not installed."
        );
        assert!(settings.get_status_is_a_problem());

        state.borrow_mut().downloads.insert(
            "whisper-large-v3-turbo".into(),
            Download {
                downloaded_bytes: 35,
                total_bytes: 100,
            },
        );
        settings.set_runtime_status("Preparing model".into());
        settings.set_indicator_status("Downloading 35%".into());
        settings.set_status_is_a_problem(false);
        super::sync_idle_status(&settings.as_weak(), &state);
        assert_eq!(settings.get_runtime_status(), "Preparing model");
        assert_eq!(settings.get_indicator_status(), "Downloading 35%");
        assert!(!settings.get_status_is_a_problem());

        state.borrow_mut().downloads.clear();
        state.borrow_mut().models[0].installed = true;
        super::sync_idle_status(&settings.as_weak(), &state);
        assert_eq!(settings.get_runtime_status(), "Preparing model");
        assert_eq!(
            settings.get_indicator_status(),
            "Speech model is still being prepared."
        );
        assert!(!settings.get_status_is_a_problem());
    }

    #[test]
    fn startup_hotkey_conflicts_stay_on_their_row_instead_of_occupying_the_footer() {
        assert_eq!(
            hotkey_rejection_global_message(
                UiLocale::Russian,
                -1,
                Some(HotkeyRejection::RegistrationFailed),
            ),
            None,
        );
        assert_eq!(
            hotkey_rejection_global_message(
                UiLocale::Russian,
                0,
                Some(HotkeyRejection::RegistrationFailed),
            ),
            Some("Сочетание уже занято. Выберите другое."),
        );
        assert_eq!(
            hotkey_rejection_global_message(UiLocale::Russian, 0, None),
            None
        );
    }

    #[test]
    fn a_language_change_does_not_replace_an_active_download_status() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        assert!(can_refresh_idle_status(&state));

        state.downloads.insert(
            "whisper-large-v3-turbo".to_owned(),
            Download {
                downloaded_bytes: 1,
                total_bytes: 2,
            },
        );

        assert!(!can_refresh_idle_status(&state));
    }
}

#[cfg(test)]
mod settings_render_evidence {
    use std::{fs, io::BufWriter};

    use rust_protocol::{HotkeyAction, HotkeyRejection, SpeechOutputMode};
    use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};

    use super::{hotkey_rows, hotkeys_summary};
    use crate::{
        AppState, SavedSettings, SpeechBackend,
        localization::{UiLocale, UiText, render},
    };

    /// Renders the Shortcuts page with a refused pause chord and an
    /// unconfirmed paste in the footer, the two states the review found
    /// truncated. Runs only when SAYFLEX_SETTINGS_RENDER_OUTPUT names a PNG.
    #[test]
    fn render_hotkeys_page_when_requested() {
        let Some(output) = std::env::var_os("SAYFLEX_SETTINGS_RENDER_OUTPUT") else {
            return;
        };
        let code = std::env::var("SAYFLEX_SETTINGS_RENDER_LOCALE").unwrap_or_else(|_| "ru".into());
        let locale = match code.as_str() {
            "en" => UiLocale::English,
            "ru" => UiLocale::Russian,
            "de" => UiLocale::German,
            other => panic!("add {other} to the render harness"),
        };
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let seed = crate::SettingsWindow::new().unwrap();
        if code != "en" {
            slint::select_bundled_translation(&code).unwrap();
        }
        let settings = crate::SettingsWindow::new().unwrap();

        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.ui_locale = locale;
        state.hotkey_errors.insert(
            HotkeyAction::PauseResume,
            HotkeyRejection::RegistrationFailed,
        );
        state.registered_hotkeys.pause_resume.enabled = false;
        // A refused edit whose previous chord still works: the longest hint.
        state.hotkey_errors.insert(
            HotkeyAction::CorrectLayout,
            HotkeyRejection::RegistrationFailed,
        );
        settings.set_hotkey_rows(ModelRc::new(VecModel::from(hotkey_rows(&state))));
        settings.set_hotkeys_summary(hotkeys_summary(&state).into());
        settings.set_hotkeys_summary_signal(true);
        let footer = render(
            locale,
            UiText::PasteDispatched,
            &[("delivery", "b1780a9e"), ("milliseconds", "2783")],
        );
        settings.set_indicator_status(footer.into());
        settings.set_active_page(8);
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1016.0, 890.0));
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(500));
        let shot = settings.window().take_snapshot().unwrap();

        let output = std::path::PathBuf::from(output);
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut encoder = png::Encoder::new(
            BufWriter::new(fs::File::create(&output).unwrap()),
            shot.width(),
            shot.height(),
        );
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(shot.as_bytes())
            .unwrap();
        drop(seed);
    }
}

#[cfg(test)]
mod navigation_scroll_tests {
    use i_slint_backend_testing::ElementHandle;
    use slint::{ComponentHandle, LogicalPosition, LogicalSize, platform::WindowEvent};

    /// Where the last navigation item is, if it is inside the visible area at
    /// all (clipped elements are not found).
    fn about_item_y(settings: &crate::SettingsWindow) -> Option<f32> {
        ElementHandle::find_by_accessible_label(settings, "About")
            .next()
            .map(|item| item.absolute_position().y)
    }

    /// List pages (Models, Providers, History, Glossary, Hotkeys) scroll their
    /// own rows; the navigation beside them sat in a clipped, non-scrolling
    /// column, so in a short window its last items were cut off and the wheel
    /// over it did nothing.
    #[test]
    fn the_navigation_scrolls_with_the_wheel_in_a_short_window_on_every_page() {
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let seed = crate::SettingsWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let settings = crate::SettingsWindow::new().unwrap();
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, 420.0));

        let over_navigation = LogicalPosition::new(120.0, 300.0);
        let wheel = |settings: &crate::SettingsWindow, delta_y: f32| {
            // Hit-testing needs a rendered frame, as in the running window.
            let _ = settings.window().take_snapshot();
            settings.window().dispatch_event(WindowEvent::PointerMoved {
                position: over_navigation,
            });
            for _ in 0..10 {
                settings
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position: over_navigation,
                        delta_x: 0.0,
                        delta_y,
                    });
            }
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(500));
            slint::platform::update_timers_and_animations();
            let _ = settings.window().take_snapshot();
        };

        for page in [0, 3, 4, 6, 7, 8] {
            settings.set_active_page(page);
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
            // Wheel up first: list pages share one navigation, which keeps its
            // position between them.
            wheel(&settings, 120.0);
            let before = about_item_y(&settings);
            assert!(
                before.is_none(),
                "page {page}: About should be below a short window, found at {before:?}"
            );

            wheel(&settings, -120.0);
            let after = about_item_y(&settings);

            // Found means rendered and not clipped by the footer or the window.
            assert!(
                after.is_some(),
                "page {page}: the wheel over the navigation must bring About into view"
            );
        }
        drop(seed);
    }
}

#[cfg(test)]
mod winit_scroll_routing_tests {
    use super::settings_window_event_handler;
    use i_slint_backend_testing::ElementHandle;
    use i_slint_core::{
        input::{MouseEvent, TouchPhase as SlintTouchPhase},
        lengths::LogicalPoint,
        window::WindowInner,
    };
    use slint::winit_030::{
        EventResult,
        winit::{
            dpi::PhysicalPosition,
            event::{DeviceId, MouseScrollDelta, TouchPhase, WindowEvent},
        },
    };
    use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };

    fn window(
        page: i32,
        height: f32,
    ) -> (crate::SettingsWindow, impl Fn(&WindowEvent) -> EventResult) {
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let settings = crate::SettingsWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        settings.set_active_page(page);
        settings.set_model_rows(ModelRc::new(VecModel::from(
            (0..30)
                .map(|index| crate::ModelRow {
                    catalog_id: format!("fixture-{index}").into(),
                    section: "Speech".into(),
                    title: format!("Fixture model {index}").into(),
                    detail: "Static model row for scrolling".into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        settings.set_history_rows(ModelRc::new(VecModel::from(
            (0..100)
                .map(|index| crate::HistoryRow {
                    text: format!("fixture row {index}").into(),
                    detail: "fixture detail".into(),
                    origin: "local".into(),
                })
                .collect::<Vec<_>>(),
        )));
        settings.set_glossary_rows(ModelRc::new(VecModel::from(
            (0..30)
                .map(|index| crate::GlossaryRow {
                    entry_id: index.to_string().into(),
                    source: format!("source {index}").into(),
                    translation: "translated".into(),
                    languages: "EN → RU".into(),
                    context: "fixture".into(),
                    example: "fixture".into(),
                    origin: "confirmed".into(),
                    updated: "today".into(),
                })
                .collect::<Vec<_>>(),
        )));
        settings.show().unwrap();
        settings.window().set_size(LogicalSize::new(1000.0, height));
        settle(&settings);
        let state = Rc::new(RefCell::new(crate::AppState::new(
            "fixture".into(),
            rust_protocol::SpeechOutputMode::OriginalLanguage,
            crate::SpeechBackend::Cpu,
            &crate::SavedSettings::default(),
        )));
        let handler =
            settings_window_event_handler(settings.as_weak(), state, Rc::new(Cell::new(None)));
        (settings, handler)
    }

    fn settle(settings: &crate::SettingsWindow) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
        slint::platform::update_timers_and_animations();
        settings.window().take_snapshot().unwrap();
    }

    fn center(item: ElementHandle) -> LogicalPosition {
        let at = item.absolute_position();
        let size = item.size();
        LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0)
    }

    // This invokes the same closure installed on the real Winit window first.
    // Propagated events use the backend's internal wheel entrypoint and phases:
    // public PointerScrolled uses Cancelled and bypasses Winit's animation path.
    fn wheel(
        settings: &crate::SettingsWindow,
        handler: &impl Fn(&WindowEvent) -> EventResult,
        position: LogicalPosition,
        delta: MouseScrollDelta,
    ) -> bool {
        wheel_with_phase(settings, handler, position, delta, TouchPhase::Moved)
    }

    fn wheel_with_phase(
        settings: &crate::SettingsWindow,
        handler: &impl Fn(&WindowEvent) -> EventResult,
        position: LogicalPosition,
        delta: MouseScrollDelta,
        phase: TouchPhase,
    ) -> bool {
        let scale = f64::from(settings.window().scale_factor());
        handler(&WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(
                f64::from(position.x) * scale,
                f64::from(position.y) * scale,
            ),
        });
        settings
            .window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
        let intercepted = matches!(
            handler(&WindowEvent::MouseWheel {
                device_id: DeviceId::dummy(),
                delta,
                phase,
            }),
            EventResult::PreventDefault
        );
        if !intercepted {
            let (delta_x, delta_y) = match delta {
                MouseScrollDelta::LineDelta(x, y) => (x * 60.0, y * 60.0),
                MouseScrollDelta::PixelDelta(delta) => {
                    ((delta.x / scale) as f32, (delta.y / scale) as f32)
                }
            };
            let phase = match phase {
                TouchPhase::Started => SlintTouchPhase::Started,
                TouchPhase::Moved => SlintTouchPhase::Moved,
                TouchPhase::Ended => SlintTouchPhase::Ended,
                TouchPhase::Cancelled => SlintTouchPhase::Cancelled,
            };
            WindowInner::from_pub(settings.window()).process_mouse_input(MouseEvent::Wheel {
                position: LogicalPoint::new(position.x, position.y),
                delta_x,
                delta_y,
                phase,
            });
        }
        intercepted
    }

    #[test]
    fn wheel_over_header_and_footer_does_not_move_history() {
        let (settings, handler) = window(6, 720.0);
        let actions = ElementHandle::find_by_accessible_label(&settings, "Quick translation")
            .collect::<Vec<_>>();
        assert_eq!(
            actions.len(),
            2,
            "header and footer actions must both be rendered"
        );
        for item in actions {
            settings.set_history_scroll_y(-120.0);
            assert!(wheel(
                &settings,
                &handler,
                center(item),
                MouseScrollDelta::LineDelta(0.0, -1.0)
            ));
            settle(&settings);
            assert_eq!(settings.get_history_scroll_y(), -120.0);
        }
    }

    #[test]
    fn wheel_over_sidebar_moves_navigation_without_moving_history() {
        let (settings, handler) = window(6, 420.0);
        settings.set_history_scroll_y(-120.0);
        let navigation = center(
            ElementHandle::find_by_accessible_label(&settings, "Overview")
                .next()
                .unwrap(),
        );
        for _ in 0..10 {
            assert!(wheel(
                &settings,
                &handler,
                navigation,
                MouseScrollDelta::LineDelta(0.0, -1.0)
            ));
        }
        settle(&settings);
        assert_eq!(settings.get_history_scroll_y(), -120.0);
        assert!(
            ElementHandle::find_by_accessible_label(&settings, "About")
                .next()
                .is_some()
        );
    }

    #[test]
    fn production_whole_detent_moves_history_before_first_animation_frame() {
        let (settings, handler) = window(6, 720.0);
        let list = center(
            ElementHandle::find_by_element_id(&settings, "HistoryPage::list")
                .next()
                .unwrap(),
        );
        let intercepted = wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::LineDelta(0.0, -1.0),
        );
        assert!(
            (settings.get_history_scroll_y() + 60.0).abs() < 1.0,
            "one whole detent must apply immediately, before any animation frame; got {}",
            settings.get_history_scroll_y()
        );
        assert!(
            intercepted,
            "the native backend must not apply the detent twice"
        );
    }

    #[test]
    fn whole_wheel_burst_applies_all_ten_detents_without_an_animation_tail() {
        let (settings, handler) = window(6, 720.0);
        let list = center(
            ElementHandle::find_by_element_id(&settings, "HistoryPage::list")
                .next()
                .unwrap(),
        );
        for step in 1..=10 {
            assert!(wheel(
                &settings,
                &handler,
                list,
                MouseScrollDelta::LineDelta(0.0, -1.0),
            ));
            assert!(
                (settings.get_history_scroll_y() + step as f32 * 60.0).abs() < 1.0,
                "whole detent {step} must apply immediately"
            );
        }
        // A later frame must not reapply or reverse an already-consumed detent.
        for _ in 0..13 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            settings.window().take_snapshot().unwrap();
            assert!((settings.get_history_scroll_y() + 600.0).abs() < 1.0);
        }
    }

    #[test]
    fn whole_detent_moves_models_immediately_without_moving_navigation() {
        let (settings, handler) = window(3, 420.0);
        let navigation_y = ElementHandle::find_by_accessible_label(&settings, "Models")
            .next()
            .unwrap()
            .absolute_position()
            .y;
        let list = center(
            ElementHandle::find_by_element_id(&settings, "ModelsPage::list")
                .next()
                .unwrap(),
        );
        assert!(wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::LineDelta(0.0, -1.0)
        ));
        assert!((settings.get_models_scroll_y() + 60.0).abs() < 1.0);
        assert_eq!(
            ElementHandle::find_by_accessible_label(&settings, "Models")
                .next()
                .unwrap()
                .absolute_position()
                .y,
            navigation_y
        );
    }

    #[test]
    fn left_navigation_steps_immediately_on_overview_dictation_and_models() {
        let (settings, handler) = window(0, 420.0);
        let at = LogicalPosition::new(120.0, 230.0);
        for page in [0, 1, 3] {
            settings.set_active_page(page);
            settle(&settings);
            // Form pages share one viewport; list pages have their own sidebar.
            assert!(wheel(
                &settings,
                &handler,
                at,
                MouseScrollDelta::LineDelta(0.0, 10.0)
            ));
            settings.window().take_snapshot().unwrap();
            let marker_y = || {
                ElementHandle::find_by_accessible_label(&settings, "Words")
                    .next()
                    .unwrap()
                    .absolute_position()
                    .y
            };
            let before = marker_y();
            assert!(wheel(
                &settings,
                &handler,
                at,
                MouseScrollDelta::LineDelta(0.0, -1.0)
            ));
            settings.window().take_snapshot().unwrap();
            assert!((marker_y() - before + 60.0).abs() < 1.0, "page {page}");
            assert_eq!(settings.get_models_scroll_y(), 0.0);
        }
    }

    #[test]
    fn fractional_then_whole_wheel_preserves_the_queued_native_animation() {
        let (settings, handler) = window(6, 720.0);
        let list = center(
            ElementHandle::find_by_element_id(&settings, "HistoryPage::list")
                .next()
                .unwrap(),
        );
        assert!(!wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::LineDelta(0.0, -0.25)
        ));
        assert!(!wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::LineDelta(0.0, -1.0)
        ));
        assert_eq!(settings.get_history_scroll_y(), 0.0);
        let mut previous = 0.0;
        for _ in 0..13 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
            settings.window().take_snapshot().unwrap();
            let next = settings.get_history_scroll_y();
            assert!(
                next <= previous + 0.1,
                "queued animation reversed: {previous} -> {next}"
            );
            previous = next;
        }
        assert!(
            (previous + 75.0).abs() < 1.0,
            "mixed deltas ended at {previous}"
        );
    }

    #[test]
    fn whole_line_delta_inside_a_gesture_keeps_native_routing() {
        let (settings, handler) = window(6, 720.0);
        let list = center(
            ElementHandle::find_by_element_id(&settings, "HistoryPage::list")
                .next()
                .unwrap(),
        );
        for (phase, y) in [
            (TouchPhase::Started, 0.0),
            (TouchPhase::Moved, -1.0),
            (TouchPhase::Ended, 0.0),
        ] {
            assert!(!wheel_with_phase(
                &settings,
                &handler,
                list,
                MouseScrollDelta::LineDelta(0.0, y),
                phase
            ));
        }
        settle(&settings);
        assert!((settings.get_history_scroll_y() + 60.0).abs() < 1.0);
    }

    #[test]
    fn touchpad_and_horizontal_wheels_reach_native_routing() {
        let (settings, handler) = window(6, 720.0);
        let list = center(
            ElementHandle::find_by_element_id(&settings, "HistoryPage::list")
                .next()
                .unwrap(),
        );
        assert!(!wheel_with_phase(
            &settings,
            &handler,
            list,
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 0.0)),
            TouchPhase::Started,
        ));
        assert!(!wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -24.0))
        ));
        assert!((settings.get_history_scroll_y() + 24.0).abs() < 1.0);
        assert!(!wheel_with_phase(
            &settings,
            &handler,
            list,
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 0.0)),
            TouchPhase::Ended,
        ));
        settle(&settings);
        let before = settings.get_history_scroll_y();
        assert!(!wheel(
            &settings,
            &handler,
            list,
            MouseScrollDelta::LineDelta(-1.0, 0.0)
        ));
        settle(&settings);
        assert_eq!(settings.get_history_scroll_y(), before);
    }

    #[test]
    fn wheel_over_child_search_editor_does_not_scroll_the_sibling_list() {
        let (settings, handler) = window(7, 720.0);
        let field = center(
            ElementHandle::find_by_element_type_name(&settings, "Field")
                .next()
                .unwrap(),
        );
        assert!(wheel(
            &settings,
            &handler,
            field,
            MouseScrollDelta::LineDelta(0.0, -1.0)
        ));
        settle(&settings);
        assert_eq!(settings.get_glossary_scroll_y(), 0.0);
    }

    #[test]
    fn nested_glossary_editor_preserves_its_parent_list_wheel_owner() {
        let (settings, handler) = window(7, 720.0);
        settings.set_glossary_editing_id("0".into());
        settings.set_glossary_draft_source("editable source".into());
        settings.set_glossary_draft_translation("editable translation".into());
        settle(&settings);
        let field = center(
            ElementHandle::find_by_element_type_name(&settings, "Field")
                .nth(1)
                .unwrap(),
        );
        assert!(wheel(
            &settings,
            &handler,
            field,
            MouseScrollDelta::LineDelta(0.0, -1.0)
        ));
        settle(&settings);
        assert!((settings.get_glossary_scroll_y() + 60.0).abs() < 1.0);
        assert_eq!(settings.get_glossary_draft_source(), "editable source");
    }

    #[test]
    fn horizontal_wheel_pans_the_rendered_form_workspace() {
        let (settings, handler) = window(0, 720.0);
        settings.window().set_size(LogicalSize::new(700.0, 720.0));
        settle(&settings);
        let navigation = ElementHandle::find_by_accessible_label(&settings, "Overview")
            .next()
            .unwrap();
        let before = navigation.absolute_position().x;
        let at = center(navigation);
        assert!(!wheel(
            &settings,
            &handler,
            at,
            MouseScrollDelta::LineDelta(-1.0, 0.0)
        ));
        settle(&settings);
        let after = ElementHandle::find_by_accessible_label(&settings, "Overview")
            .next()
            .unwrap()
            .absolute_position()
            .x;
        assert!(
            after < before - 30.0,
            "workspace did not pan: {before} -> {after}"
        );
    }
}
