//! Deterministic, worker-free fixtures for the screen-translation visual review.
//!
//! This module is intentionally kept separate from the production coordinator:
//! opening a visual fixture must never register a hotkey, start OCR, or retain a
//! screenshot selected by the user. The bundled GPL image is only a deterministic
//! visual-review fixture.

use std::error::Error;

use slint::{ComponentHandle, LogicalSize};

use crate::ScreenTranslationPreviewWindow;

const PREVIEW_WIDTH: f32 = 960.0;
const PREVIEW_HEIGHT: f32 = 614.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenTranslationPreviewState {
    Result,
    Editing,
    Saved,
    SaveError,
    Expired,
}

impl ScreenTranslationPreviewState {
    #[cfg(test)]
    const ALL: [Self; 5] = [
        Self::Result,
        Self::Editing,
        Self::Saved,
        Self::SaveError,
        Self::Expired,
    ];

    fn slint_value(self) -> i32 {
        match self {
            Self::Result => 0,
            Self::Editing => 1,
            Self::Saved => 2,
            Self::SaveError => 3,
            Self::Expired => 4,
        }
    }

    #[cfg(test)]
    fn slug(self) -> &'static str {
        match self {
            Self::Result => "image-result",
            Self::Editing => "editing",
            Self::Saved => "saved",
            Self::SaveError => "save-error",
            Self::Expired => "expired-image",
        }
    }
}

pub(crate) fn requested_state() -> Option<ScreenTranslationPreviewState> {
    std::env::args().find_map(|argument| {
        let value = argument.strip_prefix("--screen-translation-preview=")?;
        match value {
            "result" | "image-result" => Some(ScreenTranslationPreviewState::Result),
            "editing" => Some(ScreenTranslationPreviewState::Editing),
            "saved" => Some(ScreenTranslationPreviewState::Saved),
            "save-error" | "error" => Some(ScreenTranslationPreviewState::SaveError),
            "expired" | "expired-image" => Some(ScreenTranslationPreviewState::Expired),
            _ => None,
        }
    })
}

pub(crate) fn run_preview() -> Result<(), Box<dyn Error>> {
    let state = requested_state().unwrap_or(ScreenTranslationPreviewState::Result);
    let window = configured_window(state)?;
    window.show()?;
    slint::run_event_loop()?;
    Ok(())
}

/// The Battle for Wesnoth screenshot (GPL, attributed in
/// docs/evidence/screen-translation-preview) from the source tree. Only the
/// developer preview reads it, at run time; a shipped build shows the preview
/// without it, so no GPL image is compiled into SayFlex.
fn fixture_image() -> slint::Image {
    #[cfg(any(test, debug_assertions, feature = "inspect"))]
    {
        let asset = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/battle-for-wesnoth-1.12-screen-translation-preview.jpg");
        slint::Image::load_from_path(&asset).unwrap_or_default()
    }
    #[cfg(not(any(test, debug_assertions, feature = "inspect")))]
    {
        slint::Image::default()
    }
}

fn configured_window(
    state: ScreenTranslationPreviewState,
) -> Result<ScreenTranslationPreviewWindow, slint::PlatformError> {
    let window = ScreenTranslationPreviewWindow::new()?;
    window.set_fixture_image(fixture_image());
    window.set_preview_state(state.slint_value());
    window.set_editor_visible(matches!(
        state,
        ScreenTranslationPreviewState::Editing | ScreenTranslationPreviewState::SaveError
    ));
    window.set_view_mode(3);
    window
        .window()
        .set_size(LogicalSize::new(PREVIEW_WIDTH, PREVIEW_HEIGHT));
    Ok(window)
}

#[cfg(test)]
mod tests {
    use std::{fs, io::BufWriter, path::Path};

    use slint::{ComponentHandle, LogicalSize};

    use super::{PREVIEW_HEIGHT, PREVIEW_WIDTH, ScreenTranslationPreviewState, configured_window};

    const SOURCE: &str = include_str!("../ui/screen_translation.slint");
    const APP_SOURCE: &str = include_str!("../ui/app.slint");
    const DRIVER: &str = include_str!("screen_translation_preview.rs");

    #[test]
    fn preview_window_is_frameless_but_does_not_stay_above_other_apps() {
        for contract in [
            "no-frame: true",
            "always-on-top: false",
            "background: transparent",
            "in-out property <int> view-mode",
            "in-out property <bool> pinned",
            "in-out property <bool> editor-visible",
            "callback choose-view(int)",
            "callback toggle-pin()",
            "callback edit-block(int)",
            "callback save-edit()",
            "callback confirm-edit()",
            "callback cancel-edit()",
            "callback retry-save()",
        ] {
            assert!(
                SOURCE.contains(contract),
                "missing live preview contract: {contract}"
            );
        }
        let run_preview = DRIVER
            .split("pub(crate) fn run_preview")
            .nth(1)
            .expect("run_preview should exist")
            .split("fn configured_window")
            .next()
            .expect("configured_window should follow run_preview");
        assert!(
            !run_preview.contains("configure_standard_app_window"),
            "the visual preview must not be wrapped in the old standard window chrome"
        );
        assert!(
            !SOURCE.contains("preferred-width: 1120px"),
            "the preview must use the compact overlay proportions"
        );
    }

    #[test]
    fn preview_actions_change_the_visible_state() {
        let window = configured_window(ScreenTranslationPreviewState::Result)
            .expect("preview should instantiate");

        let surface_size = window.window().size();
        assert_eq!(surface_size.width, PREVIEW_WIDTH as u32);
        assert_eq!(surface_size.height, PREVIEW_HEIGHT as u32);
        assert!(!window.get_dim_other_blocks());
        assert!(!window.get_save_confirmation_visible());

        assert_eq!(window.get_view_mode(), 3);
        window.invoke_choose_view(1);
        assert_eq!(window.get_view_mode(), 1);
        window.invoke_choose_view(2);
        assert_eq!(window.get_view_mode(), 2);
        window.invoke_choose_view(3);
        assert_eq!(window.get_view_mode(), 3);

        assert!(!window.get_pinned());
        window.invoke_toggle_pin();
        assert!(window.get_pinned());
        window.invoke_toggle_pin();
        assert!(!window.get_pinned());

        window.invoke_select_block(3);
        assert_eq!(window.get_selected_block(), 3);
        assert!(!window.get_copied());
        window.invoke_copy_text();
        assert!(window.get_copied());

        assert_eq!(window.get_unit_translation(), "Кочевник · быстрый, стойкий");
        assert_eq!(window.get_end_turn_translation(), "Завершить ход");
        assert!(!window.get_editor_visible());
        window.invoke_keyboard_edit_selected();
        assert!(window.get_editor_visible());
        assert!(window.get_dim_other_blocks());
        assert_eq!(window.get_editor_panel_x(), 488.0);
        assert_eq!(window.get_editor_panel_y(), 292.0);
        assert_eq!(
            window.get_editor_original(),
            "Khalifate Human · quick, resilient"
        );
        assert_eq!(
            window.get_editor_translation(),
            "Кочевник · быстрый, стойкий"
        );
        assert_eq!(
            window.window().size(),
            surface_size,
            "opening correction must not create or reveal a second side window"
        );
        window.set_editor_translation("Воин-кочевник · быстрый, стойкий".into());
        window.invoke_commit_edit();
        assert_eq!(
            window.get_unit_translation(),
            "Воин-кочевник · быстрый, стойкий"
        );
        assert_eq!(
            window.get_end_turn_translation(),
            "Завершить ход",
            "saving one image block must not overwrite another block"
        );
        assert_eq!(window.get_preview_state(), 0);
        assert!(!window.get_save_confirmation_visible());
        assert!(!window.get_editor_visible());
        assert!(!window.get_dim_other_blocks());

        window.invoke_select_block(4);
        assert!(!window.get_editor_visible());
        window.invoke_edit_block(4);
        assert_eq!(window.get_editor_original(), "End Turn");
        assert_eq!(window.get_editor_translation(), "Завершить ход");
        window.set_editor_translation("Закончить ход".into());
        window.invoke_save_edit();
        assert_eq!(window.get_end_turn_translation(), "Закончить ход");

        window.invoke_edit_block(4);
        window.invoke_cancel_edit();
        assert!(!window.get_editor_visible());
        assert!(!window.get_save_confirmation_visible());

        window.invoke_edit_block(4);
        window.invoke_confirm_edit();
        assert_eq!(window.get_preview_state(), 2);
        assert!(!window.get_editor_visible());

        window.set_preview_state(3);
        window.set_editor_visible(true);
        assert!(!window.get_save_confirmation_visible());
        window.invoke_retry_save();
        assert_eq!(window.get_preview_state(), 2);
        assert!(window.get_save_confirmation_visible());
        assert!(!window.get_editor_visible());

        let editing = configured_window(ScreenTranslationPreviewState::Editing)
            .expect("editing fixture should instantiate");
        assert!(editing.get_editor_visible());
        assert_eq!(editing.get_preview_state(), 1);

        let save_error = configured_window(ScreenTranslationPreviewState::SaveError)
            .expect("save-error fixture should instantiate");
        assert!(save_error.get_editor_visible());
        assert_eq!(save_error.get_preview_state(), 3);

        let expired = configured_window(ScreenTranslationPreviewState::Expired)
            .expect("expired fixture should instantiate");
        assert!(!expired.get_editor_visible());
        assert_eq!(expired.get_preview_state(), 4);

        window.invoke_select_block(0);
        assert!(!window.get_editor_visible());
        window.invoke_edit_block(0);
        assert_eq!(window.get_editor_original(), "Menu");
        assert_eq!(window.get_editor_translation(), "Меню");
        assert_eq!(window.get_editor_panel_x(), 164.0);
        assert_eq!(window.get_editor_panel_y(), 30.0);

        assert_eq!(window.get_drag_request_count(), 0);
        assert_eq!(window.get_close_request_count(), 0);
        assert_eq!(window.get_delete_request_count(), 0);

        window.invoke_request_drag();
        window.invoke_request_close();
        window.invoke_request_delete_image();

        assert_eq!(window.get_drag_request_count(), 1);
        assert_eq!(window.get_close_request_count(), 1);
        assert_eq!(window.get_delete_request_count(), 1);
    }

    #[test]
    fn uncertain_image_blocks_show_a_marker_and_open_the_original_pixel_fragment() {
        use i_slint_backend_testing::ElementHandle;
        use slint::{
            ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel,
            platform::{Key, WindowEvent},
        };

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let mut raw = SharedPixelBuffer::<Rgba8Pixel>::new(120, 54);
        for (i, p) in raw.make_mut_slice().iter_mut().enumerate() {
            let x = i % 120;
            *p = if (80..90).contains(&x) {
                [250, 10, 190, 255].into()
            } else {
                [5, 240, 250, 255].into()
            };
        }
        let mut repaired = SharedPixelBuffer::<Rgba8Pixel>::new(120, 54);
        repaired.make_mut_slice().fill([45, 45, 45, 255].into());
        window.set_screen_crop_image(Image::from_rgba8(raw));
        window.set_screen_repaired_image(Image::from_rgba8(repaired));
        window.set_screen_use_repaired_image(true);
        window.set_screen_image_content_width(120.);
        window.set_screen_image_content_height(54.);
        window.set_screen_total_content_height(54.);
        let block = |id: &str, y, placed| crate::ScreenBlockOverlay {
            block_id: id.into(),
            source: id.into(),
            translation: id.into(),
            x: 10.,
            y,
            width: 54.,
            height: 13.,
            source_x: 10.,
            source_y: y,
            source_width: 54.,
            source_height: 13.,
            source_pixel_x: 80,
            source_pixel_y: 0,
            source_pixel_width: 10,
            source_pixel_height: 10,
            placed,
            ..Default::default()
        };
        let mut low = block("Low score", 5., true);
        let mut cut = block("Cut source", 22., false);
        let normal = block("Normal", 39., false);
        let rows = |a, b| ModelRc::new(VecModel::from(vec![a, b, normal.clone()]));
        window.set_screen_blocks(rows(low.clone(), cut.clone()));
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(480., 320.));
        let find = |label: &str| ElementHandle::find_by_accessible_label(&window, label).next();
        let press = |key: Key| {
            let text = slint::SharedString::from(key);
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        let disagreement = "Text recognition produced conflicting readings.";
        let recapture = "Zoom in on the text in the original app and select the area again.";
        let mut conflict = cut.clone();
        conflict.placed = true;
        conflict.x = 42.;
        let mut original_x = 0.;
        for mode in [1, 2, 3] {
            window.set_screen_view_mode(mode);
            conflict.ocr_readings_disagree = false;
            window.set_screen_blocks(rows(low.clone(), conflict.clone()));
            let unmarked = window.window().take_snapshot().unwrap();
            assert!(find("Review original text: Cut source").is_none());
            conflict.ocr_readings_disagree = true;
            window.set_screen_blocks(rows(low.clone(), conflict.clone()));
            let marked = window.window().take_snapshot().unwrap();
            assert!(
                unmarked.as_bytes() != marked.as_bytes(),
                "no visible marker in mode {mode}"
            );
            let marker = find("Review original text: Cut source").unwrap();
            if mode == 1 {
                original_x = marker.absolute_position().x;
            } else {
                assert!((marker.absolute_position().x - original_x - 32.).abs() <= 1.);
            }
            marker.invoke_accessible_default_action();
            assert!(find(disagreement).is_some());
            assert!(find(recapture).is_some());
            assert!(find("Low OCR confidence.").is_none());
            assert!(find("The source text may be cut off.").is_none());
            press(Key::Escape);
            assert!(find(disagreement).is_none());
            assert!(find(recapture).is_none());
            press(Key::Return);
            assert!(find(disagreement).is_some());
            assert!(find(recapture).is_some());
            press(Key::Escape);
        }
        window.set_screen_blocks(rows(low.clone(), cut.clone()));
        let before = window.window().take_snapshot().unwrap();
        low.low_confidence = true;
        cut.source_may_be_cut = true;
        cut.ocr_readings_disagree = true;
        window.set_screen_blocks(rows(low.clone(), cut.clone()));
        let marked = window.window().take_snapshot().unwrap();
        assert!(
            before.as_bytes() != marked.as_bytes(),
            "warning must be visible before hover"
        );
        find("Review original text: Low score")
            .unwrap()
            .invoke_accessible_default_action();
        assert!(find("Low OCR confidence.").is_some());
        assert!(find(recapture).is_some());
        press(Key::Escape);
        assert!(find("Review original text: Normal").is_none());
        let marker = find("Review original text: Cut source").unwrap();
        marker.invoke_accessible_default_action();
        assert!(find(disagreement).is_some());
        assert!(find("The source text may be cut off.").is_some());
        let opened = window.window().take_snapshot().unwrap();
        assert!(
            opened
                .as_slice()
                .iter()
                .any(|p| p.r == 250 && p.g == 10 && p.b == 190)
        );
        assert!(
            !opened
                .as_slice()
                .iter()
                .any(|p| p.r == 5 && p.g == 240 && p.b == 250)
        );
        assert_eq!(window.get_screen_view_mode(), 3);
        assert_eq!(window.get_screen_selected_block(), -1);
        press(Key::Escape);
        assert!(find("The source text may be cut off.").is_none());
        press(Key::Return);
        assert!(find("The source text may be cut off.").is_some());
        press(Key::Escape);
        window.set_screen_editor_translation("Unsaved".into());
        window.set_screen_editor_visible(true);
        assert_eq!(marker.accessible_enabled(), Some(false));
        marker.invoke_accessible_default_action();
        assert!(find("The source text may be cut off.").is_none());
        assert_eq!(window.get_screen_editor_translation(), "Unsaved");
        window.set_screen_editor_visible(false);
        window.set_screen_translating(true);
        assert_eq!(marker.accessible_enabled(), Some(false));
        marker.invoke_accessible_default_action();
        assert!(find("The source text may be cut off.").is_none());
        window.set_screen_translating(false);
        assert_eq!(marker.accessible_enabled(), Some(true));
        cut.ocr_readings_disagree = false;
        window.set_screen_blocks(rows(low.clone(), cut.clone()));
        find("Review original text: Cut source")
            .unwrap()
            .invoke_accessible_default_action();
        assert!(find("The source text may be cut off.").is_some());
        assert!(find(recapture).is_none());
        press(Key::Escape);
        cut.source_pixel_width = 0;
        window.set_screen_blocks(rows(low, cut));
        assert_eq!(
            find("Review original text: Cut source")
                .unwrap()
                .accessible_enabled(),
            Some(false)
        );
    }

    #[test]
    fn correction_split_and_merge_are_explicit_and_preserve_the_translation_draft() {
        use i_slint_backend_testing::ElementHandle;
        use slint::ComponentHandle;
        use std::{cell::RefCell, rc::Rc};

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let log = |action| {
            let calls = Rc::clone(&calls);
            move || calls.borrow_mut().push(action)
        };
        window.on_screen_editor_save_requested(log("save"));
        window.on_screen_editor_confirm_requested(log("glossary"));
        let selected = Rc::new(RefCell::new(Vec::new()));
        let split_log = log("split");
        let cuts = Rc::clone(&selected);
        window.on_screen_editor_split_requested(move |cut| {
            cuts.borrow_mut().push(cut);
            split_log();
        });
        window.on_screen_editor_merge_requested(log("merge"));
        window.on_screen_editor_valid_split(|text| {
            text.split_once('\n').is_some_and(|(left, right)| {
                !left.trim().is_empty() && !right.trim().is_empty() && !right.contains('\n')
            })
        });
        let options = |values: &[i32]| {
            slint::ModelRc::new(slint::VecModel::from(
                values
                    .iter()
                    .map(|&cut_fragment| crate::ScreenSplitBoundary {
                        cut_fragment,
                        before: crate::ScreenOcrRowClip {
                            x: 1,
                            y: 1,
                            width: 15,
                            height: 3,
                        },
                        after: crate::ScreenOcrRowClip {
                            x: 1,
                            y: 5,
                            width: 15,
                            height: 3,
                        },
                    })
                    .collect::<Vec<_>>(),
            ))
        };
        window.set_screen_editor_split_options(options(&[1]));
        window.set_screen_crop_image(slint::Image::from_rgba8(slint::SharedPixelBuffer::<
            slint::Rgba8Pixel,
        >::new(20, 10)));
        window.set_screen_editor_can_merge(true);
        window.set_screen_editor_original("First second".into());
        window.set_screen_editor_block_source("First second".into());
        window.set_screen_editor_translation("Baseline".into());
        window.set_screen_editor_baseline("Baseline".into());
        window.set_screen_editor_visible(true);
        window.show().unwrap();
        let find = |label: &str| {
            ElementHandle::find_by_accessible_label(&window, label)
                .next()
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let save = find("Save");
        let glossary = find("Save to glossary");
        let split = find("Split at line break");
        let merge = find("Merge with next block");
        assert_eq!(save.accessible_enabled(), Some(false));
        assert_eq!(split.accessible_enabled(), Some(false));
        assert_eq!(merge.accessible_enabled(), Some(true));
        merge.invoke_accessible_default_action();
        window.set_screen_editor_can_merge(false);
        assert_eq!(merge.accessible_enabled(), Some(false));
        window.set_screen_editor_can_merge(true);

        window.set_screen_editor_original("Fixed second".into());
        assert_eq!(merge.accessible_enabled(), Some(false));
        save.invoke_accessible_default_action();
        for invalid in ["\nSecond", "First\n", "First\n  ", "First\n\nSecond"] {
            window.set_screen_editor_original(invalid.into());
            assert_eq!(split.accessible_enabled(), Some(false), "{invalid:?}");
        }
        window.set_screen_editor_original("First\r\nSecond".into());
        window.set_screen_editor_split_options(options(&[]));
        assert_eq!(split.accessible_enabled(), Some(false));
        window.set_screen_editor_split_options(options(&[1]));
        assert_eq!(split.accessible_enabled(), Some(true));
        split.invoke_accessible_default_action();
        assert_eq!(*selected.borrow(), [1]);
        window.set_screen_editor_split_options(options(&[2, 4, 7]));
        let press = |key: slint::platform::Key| {
            use slint::platform::WindowEvent;
            let text = slint::SharedString::from(key);
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        split.invoke_accessible_default_action();
        press(slint::platform::Key::Return);
        assert_eq!(*selected.borrow(), [1]);
        press(slint::platform::Key::Escape);
        assert_eq!(window.get_screen_editor_original(), "First\r\nSecond");
        assert_eq!(window.get_screen_editor_translation(), "Baseline");
        split.invoke_accessible_default_action();
        assert!(find("Split after original line 2").accessible_enabled() != Some(false));
        press(slint::platform::Key::DownArrow);
        press(slint::platform::Key::DownArrow);
        press(slint::platform::Key::Return);
        assert_eq!(*selected.borrow(), [1, 4]);
        window.set_screen_editor_translation("Manual translation".into());
        for action in [&save, &split, &merge] {
            assert_eq!(action.accessible_enabled(), Some(false));
            action.invoke_accessible_default_action();
        }
        assert_eq!(glossary.accessible_enabled(), Some(true));
        glossary.invoke_accessible_default_action();
        assert_eq!(window.get_screen_editor_translation(), "Manual translation");
        window.set_screen_editor_original("First second".into());
        assert_eq!(merge.accessible_enabled(), Some(false));
        save.invoke_accessible_default_action();
        window.set_screen_editor_saving(true);
        assert_eq!(glossary.accessible_enabled(), Some(false));
        assert_eq!(save.accessible_enabled(), Some(false));
        assert_eq!(
            &*calls.borrow(),
            &["merge", "save", "split", "split", "glossary", "save"]
        );
    }

    #[test]
    fn image_target_menu_fits_the_toolbar_and_protects_the_active_edit() {
        use i_slint_backend_testing::ElementHandle;
        use slint::{
            ComponentHandle, LogicalSize, ModelRc, VecModel,
            platform::{Key, PointerEventButton, WindowEvent},
        };
        use std::{cell::RefCell, rc::Rc};

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        let options =
            [("", "Automatic"), ("ru", "Russian"), ("de", "German")].map(|(value, label)| {
                crate::MenuOption {
                    value: value.into(),
                    label: label.into(),
                    ..Default::default()
                }
            });
        window.set_screen_target_language_options(ModelRc::new(VecModel::from(Vec::from(options))));
        window.set_screen_source_language_label("EN".into());
        window.set_screen_target_language_code("ru".into());
        window.set_screen_target_language_index(1);
        let received = Rc::new(RefCell::new(Vec::<String>::new()));
        let events = received.clone();
        window.on_screen_target_language_requested(move |code| {
            events.borrow_mut().push(code.to_string());
        });
        window.show().unwrap();
        let find = |label: &str| {
            ElementHandle::find_by_accessible_label(&window, label)
                .next()
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        for width in [380., 460., 552., 560., 960.] {
            window.window().set_size(LogicalSize::new(width, 420.));
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
            let menu = find("Target language for this image");
            let left = menu.absolute_position().x;
            let right = left + menu.size().width;
            assert!(left >= 0. && right <= width && menu.size().width >= 80.);
            for label in [
                "Original text",
                "Original and translation",
                "Translation on the image",
                "Save file",
                "Delete image",
                "COPY TEXT",
                "Translation engine capabilities",
                "Keep window on top",
                "Close",
            ] {
                let other = find(label);
                let x = other.absolute_position().x;
                assert!(
                    right <= x || x + other.size().width <= left,
                    "overlap with {label} at {width}"
                );
            }
        }
        let menu = find("Target language for this image");
        assert_eq!(menu.accessible_enabled(), Some(true));
        menu.mock_single_click(PointerEventButton::Left);
        for key in [Key::DownArrow, Key::Return] {
            let text = slint::SharedString::from(key);
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
        }
        assert_eq!(&*received.borrow(), &["de"]);
        menu.invoke_accessible_default_action();
        find("Automatic").invoke_accessible_default_action();
        assert_eq!(&*received.borrow(), &["de", ""]);
        menu.invoke_accessible_default_action();
        window.set_screen_editor_translation("Unsaved draft".into());
        window.set_screen_editor_visible(true);
        assert_eq!(menu.accessible_enabled(), Some(false));
        if let Some(stale_choice) =
            ElementHandle::find_by_accessible_label(&window, "German").next()
        {
            stale_choice.invoke_accessible_default_action();
        }
        menu.invoke_accessible_default_action();
        assert!(
            ElementHandle::find_by_accessible_label(&window, "German")
                .next()
                .is_none()
        );
        assert_eq!(window.get_screen_editor_translation(), "Unsaved draft");
        assert_eq!(&*received.borrow(), &["de", ""]);
        window.set_screen_editor_visible(false);
        window.set_screen_translating(true);
        assert_eq!(menu.accessible_enabled(), Some(false));
        window.set_screen_translating(false);
        assert_eq!(menu.accessible_enabled(), Some(true));
        window.set_screen_image_expired(true);
        assert_eq!(menu.accessible_enabled(), Some(false));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn engine_details_follow_the_reported_attempt_and_leave_the_image_in_place() {
        use crate::screen_result_view::apply_route_capabilities;
        use i_slint_backend_testing::ElementHandle;
        use rust_protocol::TranslationBackendCapabilities;
        use slint::{
            ComponentHandle, LogicalSize, SharedString,
            platform::{Key, WindowEvent},
        };

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(380., 340.));
        let find = |label: &str| ElementHandle::find_by_accessible_label(&window, label).next();
        let button = find("Translation engine capabilities").unwrap();
        let read = || button.accessible_description().unwrap().to_string();
        let unavailable = "No engine capabilities were reported for this attempt.";
        assert_eq!(read(), unavailable);
        let image_height = window.get_screen_image_content_height();

        window.set_screen_translating(true);
        assert_eq!(read(), "Waiting for this attempt to finish.");
        window.set_screen_translating(false);
        let footer = window.get_screen_notice_height();
        apply_route_capabilities(
            &window,
            Some(TranslationBackendCapabilities {
                structured_blocks: true,
                context_instructions: false,
                glossary_guidance: false,
            }),
        );
        let mixed = read();
        assert!(mixed.contains("Structured text blocks — Supported"));
        assert!(mixed.contains("Context instructions — Not confirmed"));
        assert!(mixed.contains("Glossary guidance — Not confirmed"));
        assert!(mixed.contains("An exact glossary match can still apply to a whole block."));
        let key = |key: Key| {
            let text = SharedString::from(key);
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
        };
        button.invoke_accessible_default_action();
        assert!(find(&mixed).is_some());
        key(Key::Escape);
        assert!(find(&mixed).is_none());
        key(Key::Return);
        assert!(find(&mixed).is_some());
        key(Key::Escape);

        apply_route_capabilities(&window, Some(TranslationBackendCapabilities::structured()));
        assert!(read().contains("Glossary guidance — Supported"));
        window.set_screen_translating(true);
        assert_eq!(read(), "Waiting for this attempt to finish.");
        apply_route_capabilities(&window, None);
        window.set_screen_translating(false);
        assert_eq!(read(), unavailable);
        assert_eq!(window.get_screen_notice_height(), footer);
        assert_eq!(window.get_screen_image_content_height(), image_height);
    }

    #[test]
    fn the_gpl_screenshot_is_loaded_at_run_time_not_compiled_in() {
        assert!(!SOURCE.contains("@image-url(\"../assets/battle-for-wesnoth"));
        assert!(!SOURCE.contains("Wesnoth"));
        assert!(!APP_SOURCE.contains("Wesnoth"));
        let image = super::fixture_image();
        assert!(
            image.size().width > 0,
            "the developer preview still shows it"
        );
    }

    #[test]
    fn real_preview_asset_is_tracked_and_attributed() {
        let asset = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/battle-for-wesnoth-1.12-screen-translation-preview.jpg");
        let bytes = fs::read(&asset).expect("the real preview screenshot should be tracked");
        assert_eq!(bytes.len(), 551_908, "the approved source image changed");
        assert_eq!(&bytes[..2], &[0xff, 0xd8], "preview asset must remain JPEG");

        let attribution = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../docs/evidence/screen-translation-preview/ATTRIBUTION.md"),
        )
        .expect("the GPL screenshot attribution should be tracked");
        assert!(attribution.contains("Battle for Wesnoth"));
        assert!(attribution.contains("GNU General Public License"));
        assert!(attribution.contains("Wikimedia Commons"));
    }

    #[test]
    fn visible_controls_are_wired_and_share_the_current_overlay_theme() {
        assert!(
            APP_SOURCE.contains("import { Theme } from \"overlay_theme.slint\"")
                && SOURCE.contains("import { Theme } from \"overlay_theme.slint\""),
            "the existing translation card and screen preview must consume one Theme owner"
        );
        for wiring in [
            "root.view-requested(1)",
            "root.view-requested(2)",
            "root.view-requested(3)",
            "root.pin-requested()",
            "view-requested(mode) => { root.choose-view(mode); }",
            "pin-requested => { root.toggle-pin(); }",
            "block-edit-requested(block) => { root.edit-block(block); }",
            "save-requested => { root.save-edit(); }",
            "confirm-requested => { root.confirm-edit(); }",
            "cancel-requested => { root.cancel-edit(); }",
            "retry-requested => { root.retry-save(); }",
            "chosen(value) => { root.copy-text-requested(value); }",
            "copy-text-requested(mode) => { root.screen-copy-text-requested(mode); }",
            "copy-text-requested(mode) => { root.copy-text(); }",
            "save-file-requested => { root.save-file(); }",
            "begin-drag-requested => { root.request-drag(); }",
            "close-requested => { root.request-close(); }",
            "delete-image-requested => { root.request-delete-image(); }",
        ] {
            assert!(
                SOURCE.contains(wiring),
                "visible control is not wired: {wiring}"
            );
        }
    }

    #[test]
    fn preview_surface_keeps_the_approved_actions_and_states() {
        for label in [
            "@tr(\"Original\")",
            "@tr(\"Both\")",
            "@tr(\"On image\")",
            "@tr(\"Pin\")",
            "Save file",
            "Delete image",
            "Save",
            "Save to glossary",
            "Split at line break",
            "Merge with next block",
            "Retry",
            "Saved to glossary",
            "Image expired",
        ] {
            assert!(SOURCE.contains(label), "missing preview contract: {label}");
        }
    }

    #[test]
    fn preview_surface_declares_accessible_controls_and_readable_overlay_text() {
        assert!(SOURCE.contains("accessible-role: button"));
        assert!(SOURCE.contains("accessible-label"));
        assert!(SOURCE.contains("minimum-overlay-font-size: 12px"));
        assert!(SOURCE.contains("measured-content-height"));
        assert!(SOURCE.contains("inline-editor := TranslationCorrectionPanel"));
        assert!(!SOURCE.contains("overflow-panel"));
        assert!(!SOURCE.contains("dense-panel"));
        // Replaced text is rebuilt from its background in a copy of the
        // capture (screen_inpaint); ORIG always shows the capture itself.
        assert!(
            SOURCE.contains(
                "source: root.use-repaired-image && root.view-mode != 1 ? root.repaired-image : root.crop-image;"
            ),
            "translations must sit on the rebuilt picture, the original stays one click away"
        );
        assert!(!SOURCE.contains("for mask in root.masks"));
        assert!(SOURCE.contains("double-clicked => { root.edit-requested(); }"));
        assert!(
            !SOURCE.contains("Double-click a translation to edit"),
            "the screen-result header must not carry a permanent editing hint"
        );
        assert!(
            SOURCE.contains("init => { translation-input.focus(); }"),
            "the in-image editor must accept typing immediately after double-click"
        );
        assert!(
            !SOURCE.contains("label: \"Correct\""),
            "editing must be opened by double-clicking the translated text, not a floating button"
        );
    }

    #[test]
    fn editor_is_embedded_in_the_screen_result_without_a_parallel_window() {
        assert!(SOURCE.contains("export component ScreenImageResult"));
        assert!(SOURCE.contains("export component TranslationCorrectionPanel"));
        assert!(SOURCE.contains("editor-focusable"));
        assert!(SOURCE.contains("inline-editor := TranslationCorrectionPanel"));
        assert!(!SOURCE.contains("TranslationCorrectionWindow"));
        assert!(!SOURCE.contains("external-editor"));
    }

    #[test]
    fn render_screen_translation_artifacts() {
        let Some(output_dir) = std::env::var_os("SAYFLEX_SCREEN_PREVIEW_DIR") else {
            return;
        };
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .expect("testing platform should initialize once");

        let output_dir = Path::new(&output_dir);
        fs::create_dir_all(output_dir).expect("preview directory should be creatable");
        for state in ScreenTranslationPreviewState::ALL {
            let window = configured_window(state).expect("preview should instantiate");
            window
                .show()
                .expect("preview should show on the headless backend");
            window
                .window()
                .set_size(LogicalSize::new(PREVIEW_WIDTH, PREVIEW_HEIGHT));
            let frame = window
                .window()
                .take_snapshot()
                .expect("preview should render");
            for scale_percent in [100_u32, 125, 200] {
                let target_width = frame.width() * scale_percent / 100;
                let target_height = frame.height() * scale_percent / 100;
                let pixels = resize_rgba(
                    frame.as_bytes(),
                    frame.width(),
                    frame.height(),
                    target_width,
                    target_height,
                );
                let path = output_dir.join(format!(
                    "screen-translation-{}-{}pct.png",
                    state.slug(),
                    scale_percent
                ));
                let file = fs::File::create(&path).expect("preview file should be creatable");
                let mut encoder =
                    png::Encoder::new(BufWriter::new(file), target_width, target_height);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder
                    .write_header()
                    .expect("PNG header should be valid")
                    .write_image_data(&pixels)
                    .expect("PNG pixels should be written");
            }
            drop(window);
        }
    }

    fn resize_rgba(
        source: &[u8],
        source_width: u32,
        source_height: u32,
        target_width: u32,
        target_height: u32,
    ) -> Vec<u8> {
        if source_width == target_width && source_height == target_height {
            return source.to_vec();
        }
        let mut target = vec![0_u8; (target_width * target_height * 4) as usize];
        let x_ratio = source_width as f32 / target_width as f32;
        let y_ratio = source_height as f32 / target_height as f32;
        for target_y in 0..target_height {
            let source_y = ((target_y as f32 + 0.5) * y_ratio - 0.5)
                .clamp(0.0, source_height.saturating_sub(1) as f32);
            let y0 = source_y.floor() as u32;
            let y1 = (y0 + 1).min(source_height - 1);
            let fy = source_y - y0 as f32;
            for target_x in 0..target_width {
                let source_x = ((target_x as f32 + 0.5) * x_ratio - 0.5)
                    .clamp(0.0, source_width.saturating_sub(1) as f32);
                let x0 = source_x.floor() as u32;
                let x1 = (x0 + 1).min(source_width - 1);
                let fx = source_x - x0 as f32;
                let target_offset = ((target_y * target_width + target_x) * 4) as usize;
                for channel in 0..4 {
                    let top_left = source[((y0 * source_width + x0) * 4) as usize + channel] as f32;
                    let top_right =
                        source[((y0 * source_width + x1) * 4) as usize + channel] as f32;
                    let bottom_left =
                        source[((y1 * source_width + x0) * 4) as usize + channel] as f32;
                    let bottom_right =
                        source[((y1 * source_width + x1) * 4) as usize + channel] as f32;
                    let top = top_left + (top_right - top_left) * fx;
                    let bottom = bottom_left + (bottom_right - bottom_left) * fx;
                    target[target_offset + channel] =
                        (top + (bottom - top) * fy).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        target
    }
}
