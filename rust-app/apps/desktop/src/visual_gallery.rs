//! Pictures of every settings page with the texts the running program shows.
//!
//! The other render tests look at one state. This one is for looking at the
//! whole window after a change to a shared control: it draws each page in the
//! languages asked for, filled through the same functions that fill the real
//! window, and writes one PNG per page. It runs only on request:
//!
//! `SAYFLEX_GALLERY=<folder> SAYFLEX_GALLERY_LOCALES=ru,de cargo test gallery`

use std::{cell::RefCell, fs, io::BufWriter, path::Path, rc::Rc, time::Duration};

use i_slint_backend_testing::ElementHandle;
use rust_protocol::{
    HistoryEntry, ModelSummary, SessionId, SpeechOutputMode, Transcript, TranscriptionLatency,
    TranscriptionProviderEntry, TranscriptionProviderStatus, TranslationModelSummary,
    TranslationProviderStatus,
};
use slint::{ComponentHandle, LogicalSize, Model, ModelRc, VecModel, platform::WindowEvent};

use crate::{
    AppState, SavedSettings, SettingsWindow, SpeechBackend, localization::UiLocale,
    settings_projection::Download,
};

/// How a message reads in the catalog of a language.
pub(crate) fn in_language(code: &str, message: &str) -> String {
    let catalog = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("translations")
        .join(code)
        .join("LC_MESSAGES/sayflex-desktop.po");
    let Ok(catalog) = fs::read_to_string(catalog) else {
        return message.into();
    };
    let start = format!("msgid \"{message}\"");
    let mut lines = catalog.lines().skip_while(|line| *line != start);
    let value = lines.nth(1).and_then(|line| line.strip_prefix("msgstr \""));
    value.unwrap().trim_end_matches('"').into()
}

fn speech_models() -> Vec<ModelSummary> {
    let catalog: serde_json::Value = serde_json::from_str(include_str!(
        "../../../crates/model-manager/models/catalog.json"
    ))
    .unwrap();
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            let id = model["id"].as_str().unwrap();
            ModelSummary {
                catalog_id: id.into(),
                display_name: model["display_name"].as_str().unwrap().into(),
                description: model["description"].as_str().unwrap().into(),
                size_bytes: model["artifact"]["size_bytes"]
                    .as_u64()
                    .unwrap_or(1_600_000_000),
                installed: id == "whisper-large-v3-turbo",
                selected: id == "whisper-large-v3-turbo",
                recommended: model["tier"] == "recommended",
                supports_speech_translation: model["supports_speech_translation"]
                    .as_bool()
                    .unwrap(),
            }
        })
        .collect()
}

fn translation_models() -> Vec<TranslationModelSummary> {
    let catalog: serde_json::Value = serde_json::from_str(include_str!(
        "../../../crates/translation-engine/models/catalog.json"
    ))
    .unwrap();
    catalog["packs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pack| {
            let id = pack["id"].as_str().unwrap();
            TranslationModelSummary {
                catalog_id: id.into(),
                display_name: pack["display_name"].as_str().unwrap().into(),
                description: pack["description"].as_str().unwrap().into(),
                tier: serde_json::from_value(pack["tier"].clone()).unwrap(),
                languages: serde_json::from_value(pack["languages"].clone()).unwrap(),
                size_bytes: pack["artifacts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|artifact| artifact["size_bytes"].as_u64())
                    .sum(),
                installed: ["firefox-ru-en-v3.1", "qwen35-4b-q4", "qwen35-9b-q4"].contains(&id),
                selected: id == "qwen35-9b-q4",
                recommended: id == "firefox-ru-en-v3.1",
                license: pack["license"].as_str().unwrap().into(),
            }
        })
        .collect()
}

/// Dictation through a service, translation through another one, and models on
/// the disk: the arrangement with the longest texts.
pub(crate) fn state() -> AppState {
    let mut state = AppState::new(
        "whisper-large-v3-turbo".into(),
        SpeechOutputMode::OriginalLanguage,
        SpeechBackend::Cuda,
        &SavedSettings::default(),
    );
    state.models = speech_models();
    state.translation_models = translation_models();
    state.selected_translation_model_id = Some("qwen35-9b-q4".into());
    state.downloads.insert(
        "whisper-medium".into(),
        Download {
            downloaded_bytes: 43,
            total_bytes: 100,
        },
    );
    state.transcription_chain = ["local", "groq", "cloudflare", "azure", "deepgram", "custom"]
        .map(|id| TranscriptionProviderEntry {
            id: id.into(),
            enabled: ["groq", "azure"].contains(&id),
            endpoint: None,
            model: None,
            account: None,
        })
        .into();
    state.transcription_providers = state
        .transcription_chain
        .iter()
        .enumerate()
        .map(|(position, entry)| TranscriptionProviderStatus {
            id: entry.id.clone(),
            position,
            enabled: entry.enabled,
            available: entry.id == "groq",
            detail: if entry.id == "azure" {
                "Key refused: 401".into()
            } else {
                String::new()
            },
            has_credential: ["groq", "azure"].contains(&entry.id.as_str()),
            credential_hint: ["groq", "azure"]
                .contains(&entry.id.as_str())
                .then(|| "\u{2022}\u{2022}\u{2022}\u{2022}Ab12".into()),
            allowance: (entry.id == "groq").then_some(rust_protocol::RequestAllowance {
                remaining: 57,
                limit: 100,
                next_request_ms: Some(864_000),
            }),
            ..TranscriptionProviderStatus::default()
        })
        .collect();
    for entry in &mut state.translation_chain {
        entry.enabled = entry.id == "deepl";
    }
    state.translation_providers = state
        .translation_chain
        .iter()
        .enumerate()
        .map(|(position, entry)| TranslationProviderStatus {
            id: entry.id.clone(),
            position,
            enabled: entry.enabled,
            available: entry.enabled,
            detail: String::new(),
            has_credential: entry.enabled,
            credential_hint: entry
                .enabled
                .then(|| "\u{2022}\u{2022}\u{2022}\u{2022}f:fx".into()),
        })
        .collect();
    state.speech_ready = true;
    state.speech_worker_ready = true;
    state.translation_worker_ready = true;
    state.translation_enabled = true;
    state.input_ready = true;
    state.dictation_words = [
        ("SayFlex", vec!["сей флекс", "сэйфлекс"]),
        ("Qwen", vec!["квен"]),
    ]
    .map(|(written, heard)| rust_protocol::DictationWord {
        written: written.into(),
        heard: heard.into_iter().map(str::to_owned).collect(),
    })
    .into();
    state.history = (0..9)
        .map(|index| HistoryEntry {
            transcript: Transcript {
                session_id: SessionId::new(),
                text: [
                    "Проверка связи, это пример диктовки для просмотра страницы",
                    "The quick brown fox jumps over the lazy dog and keeps running through the whole forest until the line ends",
                    "Коротко",
                ][index % 3]
                    .into(),
                language: "ru".into(),
                audio_duration_ms: 3_200,
                processing_duration_ms: 210,
                provider: (index % 3 == 1).then(|| "groq".into()),
                latency: TranscriptionLatency::default(),
            },
            created_unix_ms: 1_798_276_848_000,
        })
        .collect();
    state
}

fn save(window: &slint::Window, path: &Path) {
    for _ in 0..3 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));
        slint::platform::update_timers_and_animations();
        let _ = window.take_snapshot();
    }
    let shot = window.take_snapshot().unwrap();
    let mut encoder = png::Encoder::new(
        BufWriter::new(fs::File::create(path).unwrap()),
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

fn press(settings: &SettingsWindow, key: slint::platform::Key) {
    let text: slint::SharedString = key.into();
    settings
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    settings
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn use_the_software_renderer() {
    slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: false,
            renderer_name: Some("software".into()),
        },
    )))
    .unwrap();
}

const SOURCE: &str = "A male passenger rings the conductor's bell from Mr. Ratchett's compartment. The conductor comes to the door. The passenger answers in French.";
const TRANSLATION: &str = "Мужчина-пассажир звонит в колокольчик проводника из купе мистера Рэтчетта. Проводник подходит к двери. Пассажир отвечает по-французски.";

/// Every small window in the states a user meets.
#[test]
fn gallery_of_the_small_windows_when_requested() {
    use crate::{
        ActionPalette, FirstRunWindow, InsertionNotice, MessageNotice, MicrophoneNotice,
        RewriteNotice, SelectionChooser, SupportWindow, TranslationPair, TranslationPreview,
        TranslatorWindow,
        localization::{UiText, render, text},
        translation_view::{adaptive_text_panel_height, apply_translation_preview_layout},
    };

    let Some(folder) = std::env::var_os("SAYFLEX_GALLERY") else {
        return;
    };
    let folder = std::path::PathBuf::from(folder);
    fs::create_dir_all(&folder).unwrap();
    let locales = std::env::var("SAYFLEX_GALLERY_LOCALES").unwrap_or_else(|_| "ru".into());
    use_the_software_renderer();
    let _seed = TranslatorWindow::new().unwrap();
    for code in locales.split(',') {
        slint::select_bundled_translation(code).unwrap();
        let locale = UiLocale::from_code(code).unwrap();
        let offer = render(
            locale,
            UiText::CompactModelDownloadOffer,
            &[("model", "Russian \u{2194} English"), ("size", "72 MB")],
        );
        let path = |name: &str| folder.join(format!("{code}-w-{name}.png"));

        for name in [
            "empty",
            "processing",
            "result",
            "fallback",
            "error",
            "offer",
        ] {
            let window = TranslatorWindow::new().unwrap();
            if name == "empty" {
                window.set_status_text(text(locale, UiText::ChooseTranslationModel).into());
            } else {
                window.set_source_text(SOURCE.into());
            }
            match name {
                "processing" => {
                    window.set_processing(true);
                    window.set_presentation_state(1);
                    window.set_status_text(text(locale, UiText::TranslatingNow).into());
                }
                "result" => {
                    window.set_result_text(TRANSLATION.into());
                    window.set_presentation_state(2);
                    window.set_copy_state(2);
                    window.set_status_text(
                        render(
                            locale,
                            UiText::TranslationCompletedProvider,
                            &[("provider", "DeepL")],
                        )
                        .into(),
                    );
                }
                "fallback" => {
                    // Longer than the panel: this is where text gets lost.
                    window.set_source_text(SOURCE.repeat(9).into());
                    window.set_result_text(TRANSLATION.repeat(9).into());
                    window.set_presentation_state(3);
                    window.set_notice_headline(
                        render(
                            locale,
                            UiText::TranslationProviderCredential,
                            &[("provider", "DeepL")],
                        )
                        .into(),
                    );
                    window.set_notice_detail(
                        render(
                            locale,
                            UiText::TranslationCompletedProvider,
                            &[("provider", "Qwen3.5 9B")],
                        )
                        .into(),
                    );
                }
                "error" | "offer" => {
                    window.set_presentation_state(4);
                    window.set_status_text(text(locale, UiText::NoTranslationProviderReady).into());
                    if name == "offer" {
                        window.set_presentation_state(3);
                        window.set_notice_headline(offer.clone().into());
                        window.set_model_offer_visible(true);
                        window.set_model_offer_action(text(locale, UiText::DownloadModel).into());
                    }
                }
                _ => {}
            }
            window.show().unwrap();
            save(window.window(), &path(&format!("translator-{name}")));
        }

        for checked in [true, false] {
            let window = FirstRunWindow::new().unwrap();
            crate::first_run::configure_first_run_window(&window, checked).unwrap();
            window.show().unwrap();
            save(window.window(), &path(&format!("first-run-{checked}")));
        }

        // The toolbar of a screen translation has words, signs or short words,
        // whichever the width of the window allows.
        for width in [348.0, 440.0, 584.0, 700.0, 960.0] {
            let window = crate::ScreenTranslationWindow::new().unwrap();
            window.set_screen_source_language_label("EN".into());
            window.set_screen_target_language_code(code.to_uppercase().into());
            window.set_screen_target_language_options(ModelRc::new(VecModel::from(vec![
                crate::MenuOption::default(),
            ])));
            window.show().unwrap();
            window.window().set_size(LogicalSize::new(width, 120.0));
            save(window.window(), &path(&format!("screen-{width}")));
        }

        let window = SupportWindow::new().unwrap();
        crate::support_action::configure_support_window(&window).unwrap();
        window.show().unwrap();
        save(window.window(), &path("support"));

        let window = InsertionNotice::new().unwrap();
        window.set_reason(text(locale, UiText::InsertFailedTargetChanged).into());
        window.set_preview(TRANSLATION.into());
        window.set_prepared(true);
        window.show().unwrap();
        save(window.window(), &path("notice-insertion"));

        let window = MicrophoneNotice::new().unwrap();
        window.set_reason(
            crate::microphone_notice::reason(locale, "Headset Microphone (Wireless Headset)")
                .into(),
        );
        window.set_prepared(true);
        window.show().unwrap();
        save(window.window(), &path("notice-microphone"));

        let window = RewriteNotice::new().unwrap();
        window.set_reason(text(locale, UiText::RewriteSelectionChanged).into());
        window.set_preview(TRANSLATION.repeat(3).into());
        window.set_prepared(true);
        window.show().unwrap();
        save(window.window(), &path("notice-rewrite"));

        for working in [true, false] {
            let window = MessageNotice::new().unwrap();
            window.set_heading(
                text(
                    locale,
                    if working {
                        UiText::RewriteInProgress
                    } else {
                        UiText::RewriteNotDone
                    },
                )
                .into(),
            );
            window.set_reason(
                text(
                    locale,
                    if working {
                        UiText::RewriteFirstTimeIsSlower
                    } else {
                        UiText::RewriteNeedsModel
                    },
                )
                .into(),
            );
            if !working {
                window.set_primary_label(text(locale, UiText::OpenModels).into());
            }
            window.set_working(working);
            window.set_prepared(true);
            window.show().unwrap();
            save(window.window(), &path(&format!("notice-message-{working}")));
        }

        // What a dictation is told about the limit of a speech service.
        for name in ["refused", "few", "few-next", "last", "last-next"] {
            let window = MessageNotice::new().unwrap();
            let (heading, reason) = crate::preview_modes::service_notice(locale, name);
            window.set_heading(heading.into());
            window.set_reason(reason.into());
            window.set_caution(name != "refused");
            window.set_primary_label(text(locale, UiText::OpenProviders).into());
            window.set_prepared(true);
            window.show().unwrap();
            save(window.window(), &path(&format!("notice-service-{name}")));
        }

        let window = ActionPalette::new().unwrap();
        window.set_source_text(TRANSLATION.into());
        window.set_source_panel_height(adaptive_text_panel_height(
            TRANSLATION,
            70,
            2,
            4,
            15.0,
            16.0,
        ));
        window.set_hotkey("Ctrl + Alt + F".into());
        window.set_translation_enabled(true);
        window.set_prepared(true);
        window.show().unwrap();
        save(window.window(), &path("palette"));

        let window = SelectionChooser::new().unwrap();
        window.set_source_text("ghbdtn rfr ltkf".into());
        window.set_candidate_labels(ModelRc::new(VecModel::from(vec![
            slint::SharedString::from("EN \u{2192} RU"),
            slint::SharedString::from("EN \u{2192} UK"),
        ])));
        window.set_candidate_texts(ModelRc::new(VecModel::from(vec![
            slint::SharedString::from("привет как дела"),
            slint::SharedString::from("привіт як діла"),
        ])));
        window.set_prepared(true);
        window.show().unwrap();
        save(window.window(), &path("chooser"));

        for name in [
            "short",
            "result",
            "original",
            "long-original",
            "dual",
            "processing",
            "offer",
            "dark",
        ] {
            let window = TranslationPreview::new().unwrap();
            let long = SOURCE.repeat(8);
            let (source, result) = match name {
                "short" => ("Settings", "Настройки"),
                "long-original" => (long.as_str(), TRANSLATION),
                _ => (SOURCE, TRANSLATION),
            };
            window.set_source_text(source.into());
            window.set_translated_text(if name == "processing" { "" } else { result }.into());
            window.set_processing(name == "processing");
            window.set_dual_pairs(ModelRc::new(VecModel::from(
                source
                    .split_inclusive(". ")
                    .zip(result.split_inclusive(". "))
                    .map(|(source, translation)| TranslationPair {
                        source: source.trim().into(),
                        translation: translation.trim().into(),
                    })
                    .collect::<Vec<_>>(),
            )));
            window.set_dark_text(name == "dark");
            window.set_view_mode(match name {
                "original" | "long-original" => 1,
                "dual" => 2,
                _ => 0,
            });
            if name == "offer" {
                window.set_model_offer_visible(true);
                window.set_model_offer_action(text(locale, UiText::DownloadModel).into());
                window.set_translated_text(offer.clone().into());
            }
            window.set_prepared(true);
            window.show().unwrap();
            let _ = window.window().take_snapshot();
            apply_translation_preview_layout(&window, source, result);
            let _ = window.window().take_snapshot();
            apply_translation_preview_layout(&window, source, result);
            window.set_visible_main_card_height(window.get_main_card_height());
            save(window.window(), &path(&format!("card-{name}")));
        }
    }
}

/// The recording window of every style: while the user speaks, just after the
/// keys are released, and in a long wait for the text.
#[test]
fn gallery_of_the_recording_window_when_requested() {
    use crate::visualizer::{VisualizerStyle, new_indicator};

    let Some(folder) = std::env::var_os("SAYFLEX_GALLERY") else {
        return;
    };
    let folder = std::path::PathBuf::from(folder);
    fs::create_dir_all(&folder).unwrap();
    use_the_software_renderer();
    for index in [3, 4, 5, 6, 9] {
        let style = VisualizerStyle::from_selectable_index(index).unwrap();
        let (indicator, animation) = new_indicator().unwrap();
        indicator.set_visualizer_style(index);
        indicator.set_prepared(true);
        indicator.show().unwrap();
        let windows = [indicator];
        // Two of the pictures are drawn on a thread of their own.
        let play = |frames: usize| {
            for _ in 0..frames {
                std::thread::sleep(Duration::from_millis(12));
                animation.borrow_mut().tick(&windows);
            }
        };
        let shoot = |name: &str| {
            save(
                windows[0].window(),
                &folder.join(format!("recording-{index}-{name}.png")),
            );
        };
        animation.borrow_mut().set_style(style);
        animation.borrow_mut().begin_listening();
        for _ in 0..12 {
            animation
                .borrow_mut()
                .set_microphone_signal(0.42, &[0.5; rust_protocol::AUDIO_SPECTRUM_BANDS]);
            play(2);
        }
        shoot("1-speaking");
        animation.borrow_mut().begin_processing();
        play(20);
        shoot("2-released");
        for (name, waited) in [("3-waiting", 2.0), ("4-waiting", 2.3), ("5-waiting", 2.6)] {
            animation.borrow_mut().waited = waited;
            play(3);
            shoot(name);
        }
    }
}

#[test]
fn gallery_of_the_settings_pages_when_requested() {
    let Some(folder) = std::env::var_os("SAYFLEX_GALLERY") else {
        return;
    };
    let folder = std::path::PathBuf::from(folder);
    fs::create_dir_all(&folder).unwrap();
    let locales = std::env::var("SAYFLEX_GALLERY_LOCALES").unwrap_or_else(|_| "ru".into());
    let size = std::env::var("SAYFLEX_GALLERY_SIZE").unwrap_or_else(|_| "1000x720".into());
    let (width, height) = size.split_once('x').unwrap();
    // How many times Tab is pressed on each page, with a picture after each.
    let tabs =
        std::env::var("SAYFLEX_GALLERY_TABS").map_or(0, |count| count.parse::<usize>().unwrap());
    let pages = std::env::var("SAYFLEX_GALLERY_PAGES").ok();
    use_the_software_renderer();
    let settings = SettingsWindow::new().unwrap();
    let state = Rc::new(RefCell::new(state()));
    settings.show().unwrap();
    settings.window().set_size(LogicalSize::new(
        width.parse().unwrap(),
        height.parse().unwrap(),
    ));
    for code in locales.split(',') {
        slint::select_bundled_translation(code).unwrap();
        state.borrow_mut().ui_locale = UiLocale::from_code(code).unwrap();
        settings.set_ui_locale(code.into());
        crate::settings_view::sync_visualizer_copy(&settings, crate::VisualizerStyle::default());
        crate::settings_view::sync_models(&settings.as_weak(), &state);
        crate::settings_view::sync_history(&settings.as_weak(), &state);
        crate::settings_view::sync_action_settings(&settings.as_weak(), &state);
        crate::settings_view::sync_idle_status(&settings.as_weak(), &state);
        crate::providers_view::sync_providers(&settings.as_weak(), &state);
        settings.set_word_rows(crate::words_view::rows(&state.borrow().dictation_words));
        settings.set_file_name("Планёрка 24 декабря.m4a".into());
        settings.set_file_progress_text("6:36".into());
        settings.set_file_rows(crate::settings_preview::file_rows());
        settings.set_glossary_rows(ModelRc::new(VecModel::from(
            (0..4)
                .map(|index| crate::GlossaryRow {
                    entry_id: index.to_string().into(),
                    source: "release candidate".into(),
                    translation: "предварительная версия".into(),
                    languages: "EN \u{2192} RU".into(),
                    context: "chrome.exe".into(),
                    example: "The release candidate is ready for testing".into(),
                    origin: if index % 2 == 0 {
                        "confirmed"
                    } else {
                        "corrected"
                    }
                    .into(),
                    updated: "26.12.2026".into(),
                })
                .collect::<Vec<_>>(),
        )));
        crate::settings_preview::fill_resources(&settings);
        crate::settings_preview::fill_update(&settings, UiLocale::from_code(code).unwrap());
        // Forms and bars that open inside a page.
        for name in [
            "limit-used-up",
            "key-form",
            "rewrite-form",
            "key-refused",
            "capture",
            "word-form",
            "glossary-form",
            "empty-history",
            "ask-captures",
            "ask-key",
            "ask-history",
            "ask-entry",
            "ask-word",
        ] {
            if pages.is_some() {
                break;
            }
            let (page, problem) = match name {
                "limit-used-up" | "key-form" | "rewrite-form" | "ask-key" => (4, ""),
                "key-refused" => (4, "Key refused: 401"),
                "capture" => (8, ""),
                "word-form" | "ask-word" => (11, ""),
                "glossary-form" | "ask-entry" => (7, ""),
                "ask-captures" => (2, ""),
                _ => (6, ""),
            };
            settings.set_active_page(page);
            let reported = state.borrow().transcription_providers.clone();
            if name == "limit-used-up" {
                for status in &mut state.borrow_mut().transcription_providers {
                    if status.id == "groq" {
                        status.detail = "available again in about 15 min".into();
                        status.failure =
                            Some(rust_protocol::TranslationFailureKind::QuotaExhausted);
                        status.retry_after_ms = Some(864_000);
                    }
                }
                crate::providers_view::sync_providers(&settings.as_weak(), &state);
            } else if page == 4 {
                let row = if name == "rewrite-form" {
                    "rewrite:custom"
                } else {
                    "speech:groq"
                };
                settings.set_provider_editing(row.into());
                settings.set_provider_problem_for(row.into());
                settings.set_provider_problem(problem.into());
            }
            if name == "capture" {
                settings.set_hotkey_capture_index(1);
                settings.set_hotkey_capture_label("Вставить последнюю диктовку".into());
                settings.set_hotkey_capture_value("Ctrl + Shift + Y".into());
                settings.set_hotkey_capture_valid(true);
            }
            if name == "word-form" {
                settings.set_word_editing(0);
                settings.set_word_edited_written("SayFlex".into());
                settings.set_word_edited_heard("сей флекс, сэйфлекс".into());
            }
            if name == "glossary-form"
                && let Some(row) = settings.get_glossary_rows().row_data(0)
            {
                settings.set_glossary_editing_id(row.entry_id);
                settings.set_glossary_draft_source(row.source);
                settings.set_glossary_draft_translation(row.translation);
            }
            // The question that a deleting button asks before it does anything.
            if let Some(message) = match name {
                "ask-captures" => Some("Delete now"),
                "ask-key" => Some("Remove key"),
                "ask-history" => Some("Clear history"),
                "ask-entry" | "ask-word" => Some("Delete"),
                _ => None,
            } {
                let label = in_language(code, message);
                let _ = settings.window().take_snapshot();
                // A low window does not show every one of these buttons.
                if let Some(button) =
                    ElementHandle::find_by_accessible_label(&settings, &label).next()
                {
                    button.invoke_accessible_default_action();
                }
            }
            let rows = settings.get_history_rows();
            if name == "empty-history" {
                settings.set_history_rows(ModelRc::default());
            }
            save(
                settings.window(),
                &folder.join(format!("{code}-form-{name}.png")),
            );
            settings.set_history_rows(rows);
            state.borrow_mut().transcription_providers = reported;
            crate::providers_view::sync_providers(&settings.as_weak(), &state);
            settings.set_provider_editing("".into());
            settings.set_provider_problem("".into());
            settings.set_hotkey_capture_index(-1);
            settings.set_word_editing(-1);
            settings.set_glossary_editing_id("".into());
        }
        for page in 0..13 {
            if pages
                .as_ref()
                .is_some_and(|pages| !pages.split(',').any(|asked| asked == page.to_string()))
            {
                continue;
            }
            settings.set_active_page(page);
            save(
                settings.window(),
                &folder.join(format!("{code}-{page:02}.png")),
            );
            for step in 1..=tabs {
                press(&settings, slint::platform::Key::Tab);
                save(
                    settings.window(),
                    &folder.join(format!("{code}-{page:02}-tab{step:02}.png")),
                );
            }
        }
    }
}
