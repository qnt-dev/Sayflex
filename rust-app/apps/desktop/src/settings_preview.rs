//! The settings window, filled with representative rows and no workers behind
//! it.
//!
//! Every page has states the running application only reaches occasionally — a
//! download halfway down, a key the service refused, a service below the local
//! engine that the router will never ask. Waiting for those to occur by
//! accident is not a way to design them, and a screen that has only ever been
//! seen in its resting state has not been seen.
//!
//! This is the same argument the control sheet in `design/concept-states`
//! makes, applied to the whole window.

use std::error::Error;

#[path = "scroll_comparison.rs"]
mod scroll_comparison;
#[path = "scroll_comparison_models.rs"]
mod scroll_comparison_models;

use std::{cell::RefCell, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::{
    Fact, FirstRunWindow, HistoryRow, HotkeyRow, ModelRow, ProviderRow, ResourceRow,
    SettingsWindow, SupportWindow, TranslatorWindow,
    pulse_matrix::PulseMatrixPalette,
    visualizer::{
        BroadcastMicPalette, CircularSpectrumPalette, INDICATOR_FRAME_INTERVAL, VisualizerStyle,
        WritingSlateSurface, new_settings_preview,
    },
};

pub(crate) fn requested_screen_translation_preview_state()
-> Option<crate::screen_translation_preview::ScreenTranslationPreviewState> {
    crate::screen_translation_preview::requested_state()
}

pub(crate) fn run_screen_translation_preview() -> Result<(), Box<dyn Error>> {
    crate::screen_translation_preview::run_preview()
}

pub(crate) fn support_wallet_preview_requested() -> bool {
    std::env::args().any(|argument| argument == "--support-wallet-preview")
}

pub(crate) fn run_support_wallet_preview() -> Result<(), Box<dyn Error>> {
    let requested_locale = std::env::args()
        .find_map(|argument| argument.strip_prefix("--ui-locale=").map(str::to_owned))
        .and_then(|code| crate::localization::UiLocale::from_code(&code))
        .unwrap_or(crate::localization::UiLocale::English);
    let system_locale = rust_platform_windows::user_locale_name();
    let catalog_seed = SupportWindow::new()?;
    slint::select_bundled_translation(requested_locale.resolved_code(&system_locale))?;
    let support = SupportWindow::new()?;
    drop(catalog_seed);
    crate::support_action::configure_support_window(&support)?;
    support.on_copy_bnb(|| {});
    support.on_copy_tron(|| {});
    support.on_close_requested(|| {
        let _ = slint::quit_event_loop();
    });
    support.show()?;
    crate::configure_standard_app_window(&support, "Developer support preview");
    slint::run_event_loop()?;
    Ok(())
}

pub(crate) fn requested_first_run_state() -> Option<bool> {
    std::env::args().find_map(|argument| match argument.as_str() {
        "--first-run-preview=checked" => Some(true),
        "--first-run-preview=unchecked" => Some(false),
        _ => None,
    })
}

pub(crate) fn run_first_run_preview(download_recommended: bool) -> Result<(), Box<dyn Error>> {
    let requested_locale = std::env::args()
        .find_map(|argument| argument.strip_prefix("--ui-locale=").map(str::to_owned))
        .and_then(|code| crate::localization::UiLocale::from_code(&code))
        .unwrap_or(crate::localization::UiLocale::English);
    let system_locale = rust_platform_windows::user_locale_name();
    let catalog_seed = FirstRunWindow::new()?;
    slint::select_bundled_translation(requested_locale.resolved_code(&system_locale))?;
    let window = FirstRunWindow::new()?;
    drop(catalog_seed);
    crate::first_run::configure_first_run_window(&window, download_recommended)?;
    window.on_continue_requested(|| {});
    window.show()?;
    crate::configure_standard_app_window(&window, "First-run preview");
    slint::run_event_loop()?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranslatorPreviewState {
    Empty,
    Processing,
    Result,
    Fallback,
    Unavailable,
    Error,
}

pub(crate) fn requested_translator_state() -> Option<TranslatorPreviewState> {
    std::env::args().find_map(|argument| {
        let value = argument.strip_prefix("--translator-preview=")?;
        match value {
            "empty" => Some(TranslatorPreviewState::Empty),
            "processing" => Some(TranslatorPreviewState::Processing),
            "result" => Some(TranslatorPreviewState::Result),
            "fallback" => Some(TranslatorPreviewState::Fallback),
            "unavailable" => Some(TranslatorPreviewState::Unavailable),
            "error" => Some(TranslatorPreviewState::Error),
            _ => None,
        }
    })
}

pub(crate) fn run_translator_preview() -> Result<(), Box<dyn Error>> {
    let state = requested_translator_state().unwrap_or(TranslatorPreviewState::Empty);
    let requested_locale = std::env::args()
        .find_map(|argument| argument.strip_prefix("--ui-locale=").map(str::to_owned))
        .and_then(|code| crate::localization::UiLocale::from_code(&code))
        .unwrap_or(crate::localization::UiLocale::English);
    let system_locale = rust_platform_windows::user_locale_name();
    let locale = crate::localization::active_locale(requested_locale);
    // Constructing the first component registers Slint's embedded catalogs;
    // selecting a bundle before that point returns NoTranslationsBundled.
    let catalog_seed = TranslatorWindow::new()?;
    slint::select_bundled_translation(requested_locale.resolved_code(&system_locale))?;
    let translator = TranslatorWindow::new()?;
    drop(catalog_seed);
    crate::settings_view::install_translator_keyboard_shortcut(&translator);

    let source = "SayFlex keeps the source and result visible while you review a translation.";
    match state {
        TranslatorPreviewState::Empty => {
            translator.set_status_text(
                crate::localization::text(
                    locale,
                    crate::localization::UiText::ChooseTranslationModel,
                )
                .into(),
            );
        }
        TranslatorPreviewState::Processing => {
            translator.set_source_text(source.into());
            translator.set_processing(true);
            translator.set_presentation_state(1);
            translator.set_status_text(
                crate::localization::text(locale, crate::localization::UiText::TranslatingNow)
                    .into(),
            );
        }
        TranslatorPreviewState::Result => {
            translator.set_source_text(source.into());
            translator.set_result_text(
                "SayFlex показывает исходный текст и перевод, пока вы проверяете результат.".into(),
            );
            translator.set_presentation_state(2);
            translator.set_status_text(
                crate::localization::render(
                    locale,
                    crate::localization::UiText::TranslationCompletedProvider,
                    &[("provider", "DeepL")],
                )
                .into(),
            );
        }
        TranslatorPreviewState::Fallback => {
            translator.set_source_text(source.into());
            translator.set_result_text(
                "SayFlex показывает исходный текст и перевод, пока вы проверяете результат.".into(),
            );
            translator.set_presentation_state(3);
            translator.set_notice_headline("Квота DeepL закончилась.".into());
            translator.set_notice_detail("Перевод завершён локально.".into());
            translator
                .set_status_text("Квота DeepL закончилась. Перевод завершён локально.".into());
        }
        TranslatorPreviewState::Unavailable => {
            translator.set_source_text(source.into());
            translator.set_presentation_state(4);
            translator.set_status_text(
                crate::localization::text(
                    locale,
                    crate::localization::UiText::NoTranslationProviderReady,
                )
                .into(),
            );
        }
        TranslatorPreviewState::Error => {
            translator.set_source_text(source.into());
            translator.set_presentation_state(4);
            let message = crate::localization::render(
                locale,
                crate::localization::UiText::TranslationProviderCredential,
                &[("provider", "DeepL")],
            );
            translator.set_notice_headline(message.clone().into());
            translator.set_status_text(message.into());
        }
    }
    {
        let weak = translator.as_weak();
        translator.on_translate(move || {
            let Some(translator) = weak.upgrade() else {
                return;
            };
            translator.set_processing(true);
            translator.set_presentation_state(1);
            translator.set_result_text("".into());
            translator.set_notice_headline("".into());
            translator.set_notice_detail("".into());
            translator.set_status_text(
                crate::localization::text(locale, crate::localization::UiText::TranslatingNow)
                    .into(),
            );
            let weak = translator.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(350), move || {
                if let Some(translator) = weak.upgrade() {
                    translator.set_processing(false);
                    let source = translator.get_source_text();
                    let translated = match source.trim() {
                        "SayFlex keeps the source" => Some("SayFlex сохраняет исходный текст."),
                        "SayFlex keeps the source and result visible while you review a translation." => Some(
                            "SayFlex сохраняет исходный текст и перевод видимыми, пока вы проверяете результат.",
                        ),
                        _ => None,
                    };
                    if let Some(translated) = translated {
                        translator.set_presentation_state(2);
                        translator.set_result_text(translated.into());
                        translator.set_status_text(
                            crate::localization::render(
                                locale,
                                crate::localization::UiText::TranslationCompletedProvider,
                                &[("provider", "preview")],
                            )
                            .into(),
                        );
                    } else {
                        let message = "Визуальное превью не подключено к переводчику.";
                        translator.set_presentation_state(4);
                        translator.set_notice_headline(message.into());
                        translator.set_notice_detail("".into());
                        translator.set_status_text(message.into());
                    }
                }
            });
        });
    }
    translator.on_copy_result(|| {});
    let weak = translator.as_weak();
    translator.on_swap_text(move || {
        if let Some(translator) = weak.upgrade() {
            let source = translator.get_source_text();
            translator.set_source_text(translator.get_result_text());
            translator.set_result_text(source);
        }
    });
    translator.show()?;
    crate::configure_standard_app_window(&translator, "Translator preview");
    slint::run_event_loop()?;
    Ok(())
}

/// Which page to open, from `--settings-preview=4`. Looking at one page at a
/// time is how a page gets looked at.
pub(crate) fn requested_page() -> i32 {
    let asked = std::env::args()
        .find_map(|argument| {
            argument
                .strip_prefix("--settings-preview=")
                .and_then(|value| value.parse::<i32>().ok())
        })
        .unwrap_or(0)
        // 10 is History again, with nothing in it — the state most people see
        // first, and the one easiest to leave undrawn. That took the number of
        // About, so About is 13, and 14 with a downloaded update.
        .clamp(0, 14);
    match asked {
        10 => HISTORY_PAGE,
        13 | 14 => crate::updates_view::ABOUT_PAGE,
        page => page,
    }
}

/// Where History sits in the navigation.
const HISTORY_PAGE: i32 = 6;

pub(crate) fn run_settings_preview() -> Result<(), Box<dyn Error>> {
    let compare_scroll =
        std::env::args().any(|argument| argument == "--settings-scroll-comparison");
    let _single_instance =
        rust_platform_windows::SingleInstanceGuard::acquire("Local\\SayFlex.SettingsPreview")?;
    let settings = SettingsWindow::new()?;
    if let Some(code) = std::env::args()
        .find_map(|argument| argument.strip_prefix("--ui-locale=").map(str::to_owned))
        && let Some(locale) = crate::localization::UiLocale::from_code(&code)
    {
        let system_locale = rust_platform_windows::user_locale_name();
        slint::select_bundled_translation(locale.resolved_code(&system_locale))?;
        settings.set_ui_locale(locale.code().into());
        settings.set_ui_locale_label(
            if locale == crate::localization::UiLocale::System {
                crate::localization::text(
                    crate::localization::active_locale(locale),
                    crate::localization::UiText::SystemLanguage,
                )
            } else {
                locale.display_name()
            }
            .into(),
        );
    }
    settings.set_app_version(env!("CARGO_PKG_VERSION").into());
    let preview_locale = crate::localization::UiLocale::from_code(&settings.get_ui_locale())
        .map(crate::localization::active_locale)
        .unwrap_or(crate::localization::UiLocale::English);
    settings
        .set_today(rust_platform_windows::local_date_line_for_locale(preview_locale.code()).into());
    settings.set_runtime_status("SYSTEM READY".into());
    settings.set_active_page(if compare_scroll { 3 } else { requested_page() });

    fill_overview(&settings);
    fill_dictation(&settings);
    fill_translation(&settings);
    fill_models(&settings);
    if compare_scroll {
        scroll_comparison_models::fill(&settings, preview_locale)?;
    }
    fill_providers(&settings, preview_locale);
    fill_visuals(&settings);
    fill_history(&settings);
    fill_words(&settings);
    fill_files(&settings);
    fill_update(&settings, preview_locale);
    fill_hotkeys(&settings);
    fill_resources(&settings);
    if compare_scroll {
        settings.set_audio_leaves_device(false);
        settings.set_text_leaves_device(false);
    }

    wire(&settings);
    let animation = new_settings_preview(&settings);
    let animation_timer = start_visual_preview_animation(settings.as_weak(), animation);
    settings.show()?;
    // The same native dressing the real window gets, so the preview shows the
    // whole thing including its title bar rather than the page inside a piece
    // of chrome that belongs to a different design.
    crate::configure_standard_app_window(&settings, "Settings preview");
    let _scroll_comparison = compare_scroll.then(|| {
        settings
            .window()
            .set_size(slint::LogicalSize::new(1000.0, 600.0));
        let path = std::env::args().find_map(|argument| {
            argument
                .strip_prefix("--scroll-comparison-log=")
                .map(std::path::PathBuf::from)
        });
        scroll_comparison::install(&settings, path)
    });
    slint::run_event_loop()?;
    animation_timer.stop();
    Ok(())
}

fn start_visual_preview_animation(
    settings: slint::Weak<SettingsWindow>,
    animation: Rc<RefCell<crate::visualizer::IndicatorAnimation>>,
) -> Timer {
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, INDICATOR_FRAME_INTERVAL, move || {
        if let Some(settings) = settings.upgrade() {
            animation.borrow_mut().tick_settings_preview(&settings);
        }
    });
    timer
}

/// The preview answers its own controls.
///
/// Not to imitate the application — nothing here talks to a worker — but
/// because a control that renders and does nothing is exactly the failure this
/// preview exists to catch, and a still picture cannot catch it. The rules are
/// the same ones the real handlers follow, kept deliberately short.
fn wire(settings: &SettingsWindow) {
    {
        let weak = settings.as_weak();
        settings.on_move_provider(move |from, to| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            let rows = settings.get_provider_rows();
            let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
                return;
            };
            let mut moved: Vec<ProviderRow> = rows.iter().collect();
            if from >= moved.len() || from == to {
                return;
            }
            let to = to.min(moved.len() - 1);
            let row = moved.remove(from);
            moved.insert(to, row);
            settings.set_provider_rows(ModelRc::new(VecModel::from(moved)));
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_toggle_provider(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            let rows = settings.get_provider_rows();
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let mut toggled: Vec<ProviderRow> = rows.iter().collect();
            let Some(row) = toggled.get_mut(index) else {
                return;
            };
            row.enabled = !row.enabled;
            row.state = if row.enabled {
                "Standing by"
            } else {
                "Switched off"
            }
            .into();
            row.tone = if row.enabled { "resting" } else { "off" }.into();
            settings.set_provider_rows(ModelRc::new(VecModel::from(toggled)));
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_use_provider_only(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            let rows = settings.get_provider_rows();
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let mut selected: Vec<ProviderRow> = rows.iter().collect();
            let Some(section) = selected.get(index).map(|row| row.section.clone()) else {
                return;
            };
            for (candidate, row) in selected.iter_mut().enumerate() {
                if row.section == section {
                    row.enabled = candidate == index;
                    row.state = if row.enabled {
                        "Standing by"
                    } else {
                        "Switched off"
                    }
                    .into();
                    row.tone = if row.enabled { "resting" } else { "off" }.into();
                }
            }
            settings.set_provider_rows(ModelRc::new(VecModel::from(selected)));
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_translation_delivery(move |value| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            settings.set_translation_delivery(value.clone());
            settings.set_translation_delivery_label(
                match value.as_str() {
                    "replace" => "Replace the selection",
                    "copy" => "Copy it",
                    _ => "Show a preview",
                }
                .into(),
            );
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_text_action_mode(move |value| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            settings.set_text_action_mode(value.clone());
            settings.set_text_action_mode_label(
                if value == "palette" {
                    "Always ask"
                } else {
                    "Translate at once"
                }
                .into(),
            );
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_dictation_language(move |value| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            settings.set_dictation_language(value.clone());
            settings.set_dictation_language_label(
                rust_protocol::DictationLanguage::from_code(&value)
                    .unwrap_or_default()
                    .display_name()
                    .into(),
            );
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_output_mode(move |value| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            settings.set_output_mode(value.clone());
            settings.set_output_mode_label(
                if value == "english" {
                    "Translate to English"
                } else {
                    "Original language"
                }
                .into(),
            );
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_release_mode(move |value| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            settings.set_release_mode(value.clone());
            settings.set_release_mode_label(
                if value == "efficient" {
                    "Efficient"
                } else {
                    "Fastest"
                }
                .into(),
            );
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_speech_backend(move |index| {
            if let Some(settings) = weak.upgrade() {
                settings.set_speech_backend_index(index);
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_visualizer(move |index| {
            if let Some(settings) = weak.upgrade() {
                let Some(style) = VisualizerStyle::from_selectable_index(index) else {
                    return;
                };
                settings.set_selected_visualizer(style.index());
                crate::settings_view::sync_visualizer_copy(&settings, style);
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_broadcast_mic_palette(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            if let Some(palette) = BroadcastMicPalette::from_index(index) {
                settings.set_selected_broadcast_mic_palette(palette.index());
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_circular_palette(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            if let Some(palette) = CircularSpectrumPalette::from_index(index) {
                settings.set_selected_circular_palette(palette.index());
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_flow_sphere_palette(move |index| {
            if let Some(settings) = weak.upgrade() {
                settings.set_selected_flow_sphere_palette(index.clamp(0, 1));
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_pulse_matrix_palette(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            if let Some(palette) = PulseMatrixPalette::from_index(index) {
                settings.set_selected_pulse_matrix_palette(palette.index());
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_select_writing_slate_surface(move |index| {
            let Some(settings) = weak.upgrade() else {
                return;
            };
            if let Some(surface) = WritingSlateSurface::from_index(index) {
                settings.set_selected_writing_slate_surface(surface.index());
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_translation_blur(move |value| {
            if let Some(settings) = weak.upgrade() {
                settings.set_translation_blur_radius(value.clamp(0, 8));
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_history_enabled(move |on| {
            if let Some(settings) = weak.upgrade() {
                settings.set_history_enabled(on);
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_translation_enabled(move |on| {
            if let Some(settings) = weak.upgrade() {
                settings.set_translation_enabled(on);
            }
        });
    }
    {
        let weak = settings.as_weak();
        settings.on_set_translation_warm(move |on| {
            if let Some(settings) = weak.upgrade() {
                settings.set_translation_warm(on);
            }
        });
    }
}

fn fill_overview(settings: &SettingsWindow) {
    settings.set_overview_statement("Ready to dictate".into());
    settings.set_overview_sub("Hold Ctrl + Alt + Space anywhere in Windows.".into());
    settings.set_overview_facts(ModelRc::new(VecModel::from(vec![
        Fact {
            label: "SPEECH ENGINE".into(),
            value: "CUDA".into(),
            detail: "preference: Auto".into(),
            signal: false,
        },
        Fact {
            label: "SPEECH MODEL".into(),
            value: "Whisper Large v3 Turbo".into(),
            detail: "".into(),
            signal: false,
        },
        Fact {
            label: "TRANSLATION".into(),
            value: "warm".into(),
            detail: "".into(),
            signal: false,
        },
        Fact {
            label: "HISTORY".into(),
            value: "Kept on this device: 12".into(),
            detail: "".into(),
            signal: false,
        },
    ])));
    settings.set_overview_note("A model is downloading. It resumes if it is interrupted.".into());
    settings.set_overview_note_action("Details".into());
    settings.set_overview_note_signal(true);
}

fn fill_dictation(settings: &SettingsWindow) {
    settings.set_dictation_subtitle("Local speech \u{b7} ready".into());
    settings.set_dictation_readout("Ready".into());
    settings.set_dictation_caption("hold Ctrl + Alt + Space".into());
    settings.set_speech_backend_detail(
        "CUDA verified by warm-up. The preference above is where the search starts.".into(),
    );
    settings.set_speech_backend_verified(true);
    settings.set_speech_backend_index(1);
    settings.set_output_mode_label("Original language".into());
    settings.set_release_mode_label("Fastest".into());
}

fn fill_translation(settings: &SettingsWindow) {
    settings.set_translation_model_name("Русский ↔ английский".into());
    settings.set_translation_model_detail(
        "Небольшой языковой пакет: быстрый, работает только на процессоре и не использует видеопамять."
            .into(),
    );
    settings.set_translation_ready(true);
    settings.set_translation_enabled(true);
    settings.set_translation_warm(true);
    settings.set_translation_delivery_label("Show a preview".into());
    settings.set_text_action_mode_label("Translate at once".into());
}

/// One of each thing a model row can be doing, including the two that only
/// appear while something is running.
fn fill_models(settings: &SettingsWindow) {
    settings.set_models_summary("Installed: 2".into());
    settings.set_model_rows(ModelRc::new(VecModel::from(vec![
        ModelRow {
            catalog_id: "whisper-large-v3-turbo".into(),
            section: "SPEECH".into(),
            title: "Whisper Large v3 Turbo".into(),
            detail: "Fastest large model \u{b7} recommended".into(),
            size: "1.6 GB".into(),
            state: "In use".into(),
            tone: "active".into(),
            action: "".into(),
            action_key: "".into(),
            removable: true,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: true,
            installed: true,
            progress: 0.0,
        },
        ModelRow {
            catalog_id: "whisper-large-v3".into(),
            section: "SPEECH".into(),
            title: "Whisper Large v3".into(),
            detail: "Most accurate, slower".into(),
            size: "3.1 GB".into(),
            state: "43 %".into(),
            tone: "working".into(),
            action: "Cancel".into(),
            action_key: "cancel".into(),
            removable: false,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: false,
            installed: false,
            progress: 0.43,
        },
        ModelRow {
            catalog_id: "whisper-medium".into(),
            section: "SPEECH".into(),
            title: "Whisper Medium".into(),
            detail: "Half the memory".into(),
            size: "1.5 GB".into(),
            state: "Installed".into(),
            tone: "resting".into(),
            action: "Use".into(),
            action_key: "use".into(),
            removable: true,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: false,
            installed: true,
            progress: 0.0,
        },
        ModelRow {
            catalog_id: "whisper-small".into(),
            section: "SPEECH".into(),
            title: "Whisper Small".into(),
            detail: "For older machines".into(),
            size: "480 MB".into(),
            state: "Not installed".into(),
            tone: "off".into(),
            action: "Install".into(),
            action_key: "install".into(),
            removable: false,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: false,
            installed: false,
            progress: 0.0,
        },
        // Compact language packs and contextual models are intentionally
        // separate choices: their resource cost and language coverage differ
        // too much for one undifferentiated "Translation" section.
        ModelRow {
            catalog_id: "firefox-ru-en-v3.1".into(),
            section: "БЫСТРЫЕ ЯЗЫКОВЫЕ ПАКЕТЫ".into(),
            title: "Русский ↔ английский".into(),
            detail: "Русский и английский · только CPU · без видеопамяти · MPL-2.0 · рекомендуется"
                .into(),
            size: "44.4 MB".into(),
            state: "In use".into(),
            tone: "active".into(),
            action: "".into(),
            action_key: "".into(),
            removable: true,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: true,
            installed: true,
            progress: 0.0,
        },
        ModelRow {
            catalog_id: "qwen35-4b-q4".into(),
            section: "КОНТЕКСТНЫЕ МОДЕЛИ ПЕРЕВОДА".into(),
            title: "Qwen3.5 4B · Fast".into(),
            detail: "Современная многоязычная модель 4B с локальным ускорением Vulkan. · Apache-2.0"
                .into(),
            size: "2.7 GB".into(),
            state: "Not installed".into(),
            tone: "off".into(),
            action: "Install".into(),
            action_key: "install".into(),
            removable: false,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: false,
            installed: false,
            progress: 0.0,
        },
        ModelRow {
            catalog_id: "qwen35-9b-q4".into(),
            section: "КОНТЕКСТНЫЕ МОДЕЛИ ПЕРЕВОДА".into(),
            title: "Qwen3.5 9B · Quality".into(),
            detail: "Более качественная многоязычная модель 9B для современных дискретных видеокарт. · Apache-2.0"
                .into(),
            size: "5.8 GB".into(),
            state: "Not installed".into(),
            tone: "off".into(),
            action: "Install".into(),
            action_key: "install".into(),
            removable: false,
            remove_label: "Remove".into(),
            remove_question: "Remove this model?".into(),
            removing: false,
            selected: false,
            installed: false,
            progress: 0.0,
        },
    ])));
}

/// A refused key, a service in use, and one below the local engine that the
/// router will never reach.
fn fill_providers(settings: &SettingsWindow, locale: crate::localization::UiLocale) {
    settings.set_provider_claim("Audio leaves this device for Groq".into());
    settings.set_audio_leaves_device(true);
    settings.set_text_leaves_device(false);
    settings.set_departure_badge("AUDIO LEAVES DEVICE".into());
    let mut rows = vec![
        ProviderRow {
            section: "SPEECH".into(),
            id: "speech:cloudflare".into(),
            title: "Cloudflare Workers AI".into(),
            detail: "Key refused: the service rejected this token".into(),
            enabled: true,
            available: false,
            needs_key: true,
            key_hint: "\u{2022}\u{2022}\u{2022}\u{2022}4f21".into(),
            field_label: "Account identifier".into(),
            field_value: "a1b2c3d4".into(),
            state: "Key refused".into(),
            tone: "refused".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "SPEECH".into(),
            id: "speech:groq".into(),
            title: "Groq".into(),
            detail: "Key \u{2022}\u{2022}\u{2022}\u{2022}9c07 \u{b7} Cloud speech \u{b7} availability follows your Groq account"
                .into(),
            enabled: true,
            available: true,
            needs_key: true,
            key_hint: "\u{2022}\u{2022}\u{2022}\u{2022}9c07".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "In use".into(),
            tone: "active".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "SPEECH".into(),
            id: "speech:local".into(),
            title: "This computer".into(),
            detail: "Runs on this computer \u{b7} nothing leaves it".into(),
            enabled: true,
            available: true,
            needs_key: false,
            key_hint: "".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "Standing by".into(),
            tone: "resting".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "SPEECH".into(),
            id: "speech:deepgram".into(),
            title: "Deepgram".into(),
            detail: "Key \u{2022}\u{2022}\u{2022}\u{2022}1f30 \u{b7} $200 of credit, no expiry"
                .into(),
            enabled: true,
            available: true,
            needs_key: true,
            key_hint: "\u{2022}\u{2022}\u{2022}\u{2022}1f30".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "Never reached".into(),
            tone: "off".into(),
            unreachable: true,
        },
        ProviderRow {
            section: "SPEECH".into(),
            id: "speech:custom".into(),
            title: "Custom endpoint".into(),
            detail: "Any OpenAI-compatible address \u{b7} HTTPS only".into(),
            enabled: false,
            available: false,
            needs_key: true,
            key_hint: "".into(),
            field_label: "Endpoint".into(),
            field_value: "".into(),
            state: "Switched off".into(),
            tone: "off".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "TEXT".into(),
            id: "text:local".into(),
            title: "This computer".into(),
            detail: "Runs on this computer \u{b7} nothing leaves it".into(),
            enabled: true,
            available: true,
            needs_key: false,
            key_hint: "".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "In use".into(),
            tone: "active".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "TEXT".into(),
            id: "text:deepl".into(),
            title: "DeepL".into(),
            detail: "Cloud translation \u{b7} availability follows your DeepL account".into(),
            enabled: false,
            available: false,
            needs_key: true,
            key_hint: "".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "Switched off".into(),
            tone: "off".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "TEXT".into(),
            id: "text:azure".into(),
            title: "Microsoft Azure Translator".into(),
            detail: "Cloud translation \u{b7} region is optional for global resources".into(),
            enabled: false,
            available: false,
            needs_key: true,
            key_hint: "".into(),
            field_label: "Region".into(),
            field_value: "".into(),
            state: "Switched off".into(),
            tone: "off".into(),
            unreachable: false,
        },
        ProviderRow {
            section: "TEXT".into(),
            id: "text:google".into(),
            title: "Google Cloud Translation (unsupported)".into(),
            detail: "Kept from older settings \u{b7} not supported by this version".into(),
            enabled: false,
            available: false,
            needs_key: true,
            key_hint: "".into(),
            field_label: "".into(),
            field_value: "".into(),
            state: "Switched off".into(),
            tone: "off".into(),
            unreachable: false,
        },
    ];
    rows.extend(rewriting_rows(locale));
    settings.set_provider_rows(ModelRc::new(VecModel::from(rows)));
    // `--provider-form=rewrite:openai` opens the form of one row.
    if let Some(row) = std::env::args()
        .find_map(|argument| Some(argument.strip_prefix("--provider-form=")?.into()))
    {
        settings.set_provider_editing(row);
        settings.set_provider_draft_model("claude-opus-5-6".into());
        let models: Vec<_> = (1..=30)
            .map(|index| crate::MenuOption {
                value: format!("example-model-{index}").into(),
                label: format!("example-model-{index}").into(),
                ..Default::default()
            })
            .collect();
        settings.set_provider_models(ModelRc::new(VecModel::from(models)));
    }
}

/// A service in use, one with a refused key, an own server, and the local model
/// in reserve.
fn rewriting_rows(locale: crate::localization::UiLocale) -> Vec<ProviderRow> {
    use rust_app_core::rewrite_services::{ANTHROPIC, CUSTOM, OPENAI, complete_chain};
    use rust_protocol::{RewriteProviderStatus, TranslationFailureKind};
    let mut chain = complete_chain(&[]);
    for entry in &mut chain {
        entry.enabled |= [OPENAI, ANTHROPIC].contains(&entry.id.as_str());
        if entry.id == CUSTOM {
            entry.endpoint = Some("https://openrouter.ai/api/v1".to_owned());
            entry.model = Some("vendor/example-model".to_owned());
        }
    }
    let statuses = [
        (OPENAI, Some(TranslationFailureKind::Credential)),
        (ANTHROPIC, None),
        (CUSTOM, None),
    ]
    .map(|(id, failure)| RewriteProviderStatus {
        id: id.to_owned(),
        has_credential: true,
        credential_hint: Some("\u{2022}\u{2022}\u{2022}\u{2022}9c07".to_owned()),
        failure,
    });
    crate::rewriting_view::rows(&chain, &statuses, locale)
}

fn fill_visuals(settings: &SettingsWindow) {
    settings.set_selected_visualizer(5);
    crate::settings_view::sync_visualizer_copy(settings, VisualizerStyle::FlowSphere);
}

fn fill_history(settings: &SettingsWindow) {
    // `--settings-preview=10` shows the page with nothing on it: the state most
    // people see first, and the one easiest to leave undrawn.
    if std::env::args().any(|argument| argument == "--settings-preview=10") {
        settings.set_history_scope("Nothing kept yet".into());
        settings.set_history_rows(ModelRc::new(VecModel::from(Vec::new())));
        return;
    }
    settings.set_history_scope("Kept: 12 \u{b7} sent to a service: 3".into());
    let mut rows = vec![
        HistoryRow {
            text: "\u{41f}\u{440}\u{43e}\u{432}\u{435}\u{440}\u{43a}\u{430} \u{441}\u{432}\u{44f}\u{437}\u{438}, \u{44d}\u{442}\u{43e} \u{442}\u{435}\u{441}\u{442}\u{43e}\u{432}\u{430}\u{44f} \u{434}\u{438}\u{43a}\u{442}\u{43e}\u{432}\u{43a}\u{430}".into(),
            detail: "ru \u{b7} 3.2s audio \u{b7} 210ms release \u{b7} prepared".into(),
            origin: "local".into(),
        },
        HistoryRow {
            text: "The quick brown fox jumps over the lazy dog".into(),
            detail: "en \u{b7} 2.8s audio \u{b7} 340ms release \u{b7} via Groq".into(),
            origin: "remote".into(),
        },
        HistoryRow {
            text: "Recovered after the recording was interrupted".into(),
            detail: "en \u{b7} 1.4s audio \u{b7} 180ms processing".into(),
            origin: "local".into(),
        },
    ];
    for index in 4..=12 {
        rows.push(HistoryRow {
            text: format!("Representative retained dictation {index}").into(),
            detail: format!(
                "en \u{b7} {}.{}s audio \u{b7} on this device",
                index / 2,
                index % 2
            )
            .into(),
            origin: if index == 7 || index == 11 {
                "remote"
            } else {
                "local"
            }
            .into(),
        });
    }
    settings.set_history_rows(ModelRc::new(VecModel::from(rows)));
}

fn fill_words(settings: &SettingsWindow) {
    let words = [
        ("SayFlex", "сей флекс, сэйфлекс, say flex"),
        ("Qwen", "квен"),
        ("Наталья Викторовна", ""),
        ("скоро вернусь", "брб"),
    ];
    let words = words
        .into_iter()
        .filter_map(|(written, heard)| rust_app_core::dictation_words::normalized(written, heard))
        .collect::<Vec<_>>();
    settings.set_word_rows(crate::words_view::rows(&words));
}

pub(crate) fn file_rows() -> ModelRc<crate::FileTranscriptRow> {
    let passages = [
        (
            0,
            "Доброе утро. Сегодня у нас три вопроса: бюджет, новый офис и отпуска.",
        ),
        (
            9_400,
            "Бюджет вырос на одиннадцать процентов по сравнению с прошлым годом. Большая часть ушла на оборудование и обучение, и нам ещё предстоит решить, кто оплатит вторую серверную.",
        ),
        (
            24_000,
            "Предлагаю отложить решение до января. К этому времени поставщики пришлют окончательные предложения.",
        ),
    ];
    let segments: Vec<_> = (0..12)
        .flat_map(|round| {
            passages.map(|(start, text)| rust_protocol::FileSegment {
                start_ms: round * 33_000 + start,
                end_ms: round * 33_000 + start + 8_000,
                text: text.to_owned(),
            })
        })
        .collect();
    crate::files_view::rows(&segments)
}

fn fill_files(settings: &SettingsWindow) {
    settings.set_file_name("Планёрка 24 декабря.m4a".into());
    settings.set_file_progress_text("6:36".into());
    settings.set_file_rows(file_rows());
}

pub(crate) fn fill_update(settings: &SettingsWindow, locale: crate::localization::UiLocale) {
    use crate::localization::{UiText, render};

    let ready = std::env::args().any(|argument| argument == "--settings-preview=14");
    let (state, text) = if ready {
        ("ready", UiText::UpdateReady)
    } else {
        ("available", UiText::UpdateAvailable)
    };
    settings.set_updates_supported(true);
    settings.set_update_known(true);
    settings.set_update_state(state.into());
    settings
        .set_update_text(render(locale, text, &[("version", "0.9.0"), ("size", "195 MB")]).into());
}

fn fill_hotkeys(settings: &SettingsWindow) {
    settings.set_hotkeys_summary("Shortcuts active: 5 of 5".into());
    settings.set_hotkey_rows(ModelRc::new(VecModel::from(vec![
        HotkeyRow {
            action: "dictate".into(),
            keys: "Ctrl + Alt + Space".into(),
            name: "Dictate".into(),
            detail: "Records while held \u{b7} transcribes and inserts on release".into(),
            state: "Held".into(),
            tone: "active".into(),
            problem: false,
            enabled: true,
            toggle_enabled: true,
            is_default: true,
            locked_reason: "".into(),
            mode: "recording".into(),
            mode_value: "Hold or tap".into(),
            mode_key: "tap".into(),
        },
        HotkeyRow {
            action: "insert_last".into(),
            keys: "Ctrl + Alt + V".into(),
            name: "Insert latest dictation".into(),
            detail: "Places the newest transcript where the caret is now".into(),
            state: "Held".into(),
            tone: "resting".into(),
            problem: false,
            enabled: true,
            toggle_enabled: true,
            is_default: true,
            locked_reason: "".into(),
            mode: "".into(),
            mode_value: "".into(),
            mode_key: "".into(),
        },
        HotkeyRow {
            action: "correct_layout".into(),
            keys: "Ctrl + Alt + K".into(),
            name: "Correct layout".into(),
            detail: "Offers RU/EN candidates for the selection \u{b7} never automatic".into(),
            state: "Held".into(),
            tone: "resting".into(),
            problem: false,
            enabled: true,
            toggle_enabled: true,
            is_default: true,
            locked_reason: "".into(),
            mode: "".into(),
            mode_value: "".into(),
            mode_key: "".into(),
        },
        HotkeyRow {
            action: "translate".into(),
            keys: "Ctrl + Alt + F".into(),
            name: "Act on selection".into(),
            detail: "Captures the selection once and acts on it".into(),
            state: "Held".into(),
            tone: "resting".into(),
            problem: false,
            enabled: true,
            toggle_enabled: true,
            is_default: true,
            locked_reason: "".into(),
            mode: "text-action".into(),
            mode_value: "Translate at once".into(),
            mode_key: "adaptive".into(),
        },
        HotkeyRow {
            action: "pause_resume".into(),
            keys: "Ctrl + Alt + P".into(),
            name: "Pause input features".into(),
            detail: "Always available as the recovery shortcut; press again to resume".into(),
            state: "Ready".into(),
            tone: "resting".into(),
            problem: false,
            enabled: true,
            toggle_enabled: false,
            is_default: true,
            locked_reason: "".into(),
            mode: "".into(),
            mode_value: "".into(),
            mode_key: "".into(),
        },
    ])));
}

pub(crate) fn fill_resources(settings: &SettingsWindow) {
    settings.set_resources_can_unload(true);
    settings.set_resource_rows(ModelRc::new(VecModel::from(vec![
        ResourceRow {
            id: "speech".into(),
            state: "ready".into(),
            tone: "resting".into(),
            cpu: "0.3 %".into(),
            ram: "846 MB".into(),
            gpu: "0.0 %".into(),
            vram: "2.04 GB".into(),
            can_unload: true,
        },
        ResourceRow {
            id: "translation".into(),
            state: "working".into(),
            tone: "working".into(),
            cpu: "7.8 %".into(),
            ram: "1.62 GB".into(),
            gpu: "12.4 %".into(),
            vram: "3.18 GB".into(),
            can_unload: false,
        },
        ResourceRow {
            id: "ocr".into(),
            state: "not-loaded".into(),
            tone: "off".into(),
            cpu: "—".into(),
            ram: "—".into(),
            gpu: "—".into(),
            vram: "—".into(),
            can_unload: false,
        },
    ])));
}
