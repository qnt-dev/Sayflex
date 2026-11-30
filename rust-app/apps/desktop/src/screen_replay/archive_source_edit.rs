//! Inspect-only replay of a source correction in a retained screen result.

use std::{cell::RefCell, fs::File, time::Duration};

use rust_protocol::{
    BlockCompletion, RequestId, ScreenTextBlock, TranslationLanguage, TranslationWorkerCommand,
};
use slint::{
    ComponentHandle, LogicalPosition, Model, SharedString, Window,
    platform::{Key, PointerEventButton, WindowEvent},
};

use super::ScreenReplayProbe;
use crate::{
    RuntimeUi,
    screen_result::{ScreenResultBlockSnapshot, ScreenResultSnapshot},
    screen_result_window::ScreenResultWindowSlot,
};

const EDITED_BLOCK: &str = "screen-block-0002";
const TYPO: &str = "software Ul";
const CORRECTION: &str = "software UI";
const SEED_REVISION: u64 = 1;
const EDIT_REVISION: u64 = 2;
const TERMINAL_REVISION: u64 = 3;
const DIRECTION: (TranslationLanguage, TranslationLanguage) =
    (TranslationLanguage::English, TranslationLanguage::Russian);

#[derive(Clone, Copy, Debug)]
enum Phase {
    Ready,
    Opening,
    Editing { index: i32, handle: u64 },
    Saving,
    Translating(RequestId),
    Closing(RequestId),
    Reopening(RequestId),
}

pub(crate) struct ArchiveSourceEdit {
    capture: RequestId,
    phase: Phase,
    seed: Option<ScreenResultSnapshot>,
    expected_input: Option<ScreenTextBlock>,
    terminal: Option<ScreenResultSnapshot>,
}

impl ArchiveSourceEdit {
    pub(super) fn new(capture: RequestId) -> Self {
        Self {
            capture,
            phase: Phase::Ready,
            seed: None,
            expected_input: None,
            terminal: None,
        }
    }
}

enum Action {
    Wait,
    OpenLatest,
    OpenEditor(ScreenResultWindowSlot, i32),
    EditSource(ScreenResultWindowSlot, String),
    Close(ScreenResultWindowSlot),
    Done(String),
}

pub(crate) fn drive(runtime: &RuntimeUi, probe: &RefCell<ScreenReplayProbe>) {
    let action = {
        let mut replay = probe.borrow_mut();
        if replay.final_result.is_some() {
            return;
        }
        let Some(mut scenario) = replay.archive_source_edit.take() else {
            return;
        };
        let action = advance(&mut scenario, runtime, &replay);
        replay.archive_source_edit = Some(scenario);
        action
    };
    match action {
        Ok(Action::Wait) => (),
        Ok(Action::OpenLatest) => {
            if let Some(settings) = runtime.settings.upgrade() {
                settings.invoke_open_latest_screen_translation();
            } else {
                probe
                    .borrow_mut()
                    .finish(Err("source edit replay has no settings window".into()));
            }
        }
        Ok(Action::OpenEditor(slot, index)) => {
            slot.window.invoke_screen_block_edit_requested(index)
        }
        Ok(Action::EditSource(slot, corrected)) => {
            if let Err(error) = edit_source(&slot, &corrected) {
                probe.borrow_mut().finish(Err(error));
            }
        }
        Ok(Action::Close(slot)) => slot.window.invoke_screen_close_requested(),
        Ok(Action::Done(message)) => {
            let mut replay = probe.borrow_mut();
            replay.record(message);
            replay.finish(Ok(()));
        }
        Err(error) => probe.borrow_mut().finish(Err(error)),
    }
}

fn advance(
    scenario: &mut ArchiveSourceEdit,
    runtime: &RuntimeUi,
    replay: &ScreenReplayProbe,
) -> Result<Action, String> {
    if replay.started.elapsed() >= Duration::from_secs(45) {
        return Err(format!(
            "archive source edit timed out in {:?}",
            scenario.phase
        ));
    }
    let capture = scenario.capture;
    match scenario.phase {
        Phase::Ready => {
            let state = runtime.state.borrow();
            if runtime.screenshot_store.is_none() || !state.screenshot_retention_enabled {
                return Err("archive source edit requires the isolated retained store".into());
            }
            if !state.translation_path_ready() || !state.translation_ready {
                return Ok(Action::Wait);
            }
            if replay.loaded_model_id.as_deref() != Some("firefox-ru-en-v3.1")
                || state.selected_translation_model_id != replay.loaded_model_id
                || state
                    .translation_providers
                    .iter()
                    .any(|status| status.enabled && status.id != "local")
                || runtime
                    .screen_translation
                    .borrow()
                    .request_for_capture(capture)
                    .is_some()
            {
                return Err(
                    "archive source edit requires the local Compact route and no live seed".into(),
                );
            }
            scenario.phase = Phase::Opening;
            Ok(Action::OpenLatest)
        }
        Phase::Opening => {
            let Some(slot) = ready_slot(runtime, capture) else {
                return Ok(Action::Wait);
            };
            let snapshot =
                verified_snapshot(runtime, replay, capture, capture, SEED_REVISION, &slot)?;
            let index = snapshot
                .blocks
                .iter()
                .position(|row| row.block_id.as_str() == EDITED_BLOCK)
                .ok_or("source edit seed has no review body")?;
            let mut expected = as_input(&snapshot.blocks[index]);
            if expected.source_text.matches(TYPO).count() != 1
                || expected.source_text.contains(CORRECTION)
                || !expected.source_text.starts_with("Software is downloaded")
            {
                return Err("source edit seed must contain exactly the controlled OCR typo".into());
            }
            expected.source_text = expected.source_text.replacen(TYPO, CORRECTION, 1);
            expected.ocr_readings_disagree = false;
            let index = i32::try_from(index).map_err(|_| "source edit index out of range")?;
            scenario.seed = Some(snapshot);
            scenario.expected_input = Some(expected);
            scenario.phase = Phase::Editing {
                index,
                handle: slot.handle(),
            };
            Ok(Action::OpenEditor(slot, index))
        }
        Phase::Editing { index, handle } => {
            let Some(slot) = ready_slot(runtime, capture) else {
                return Ok(Action::Wait);
            };
            if !slot.window.get_screen_editor_visible() {
                return Ok(Action::Wait);
            }
            let window = slot.window.window();
            let size = window.size();
            if window.scale_factor() != 1.0 || size.width != 439 {
                return Err("source edit replay needs the 439-pixel, 96-DPI editor layout".into());
            }
            if size.height < 340 {
                // Opening the editor can schedule the native resize for the next frame.
                return Ok(Action::Wait);
            }
            let seed = scenario
                .seed
                .as_ref()
                .ok_or("missing original archive snapshot")?;
            let row = &seed.blocks[index as usize];
            let active = runtime.active_screen_editor.borrow();
            let editor = active
                .as_ref()
                .ok_or("source edit did not open the real editor")?;
            let key = editor.state.key();
            if slot.handle() != handle
                || editor.host_window_handle != handle
                || editor.block_index != index
                || slot.window.get_screen_selected_block() != index
                || key.request_id != capture
                || key.revision != SEED_REVISION
                || key.block_id != row.block_id
                || slot.window.get_screen_editor_original().as_str() != row.source
                || slot.window.get_screen_editor_translation().as_str() != row.translation
                || slot.window.get_screen_editor_direction().as_str() != "EN → RU"
            {
                return Err("source edit opened the wrong revision or block".into());
            }
            let corrected = scenario
                .expected_input
                .as_ref()
                .ok_or("missing corrected source")?
                .source_text
                .clone();
            scenario.phase = Phase::Saving;
            Ok(Action::EditSource(slot, corrected))
        }
        Phase::Saving => Ok(Action::Wait),
        Phase::Translating(request) => {
            if !replay.completed {
                return Ok(Action::Wait);
            }
            let Some(slot) = ready_slot(runtime, request) else {
                return Ok(Action::Wait);
            };
            let snapshot =
                verified_snapshot(runtime, replay, capture, request, TERMINAL_REVISION, &slot)?;
            let seed = scenario
                .seed
                .as_ref()
                .ok_or("missing original archive snapshot")?;
            let expected = scenario
                .expected_input
                .as_ref()
                .ok_or("missing accepted edit")?;
            for (row, original) in snapshot.blocks.iter().zip(&seed.blocks) {
                if original.block_id == expected.block_id {
                    if as_input(row) != *expected || row.translation == row.source {
                        return Err(
                            "the edited row lost its correction, geometry, or translation".into(),
                        );
                    }
                } else if !same_row(row, original) {
                    return Err("the source correction changed a sibling row".into());
                }
            }
            scenario.terminal = Some(snapshot);
            scenario.phase = Phase::Closing(request);
            Ok(Action::Close(slot))
        }
        Phase::Closing(request) => {
            if runtime
                .screen_result_windows
                .borrow()
                .slot_for_request(request)
                .is_some()
                || runtime
                    .screen_translation
                    .borrow()
                    .request_for_capture(capture)
                    .is_some()
            {
                return Ok(Action::Wait);
            }
            scenario.phase = Phase::Reopening(request);
            Ok(Action::OpenLatest)
        }
        Phase::Reopening(request) => {
            let Some(slot) = ready_slot(runtime, capture) else {
                return Ok(Action::Wait);
            };
            let restored =
                verified_snapshot(runtime, replay, capture, capture, TERMINAL_REVISION, &slot)?;
            let terminal = scenario
                .terminal
                .as_ref()
                .ok_or("missing terminal edit snapshot")?;
            if restored.context != terminal.context
                || restored.route_capabilities != terminal.route_capabilities
                || restored
                    .blocks
                    .iter()
                    .zip(&terminal.blocks)
                    .any(|(row, previous)| !same_row(row, previous))
            {
                return Err("reopened archive differs from the completed source edit".into());
            }
            Ok(Action::Done(format!(
                "archive_source_edit_verified=true capture={capture} request={request} reopened={} revision={}",
                restored.request_id, restored.revision,
            )))
        }
    }
}

pub(crate) fn observe_dispatch(
    replay: &mut ScreenReplayProbe,
    request: RequestId,
    command: &TranslationWorkerCommand,
) {
    let result = check_dispatch(replay, request, command);
    match result {
        Ok(()) => replay.record(format!(
            "archive_source_edit_dispatched=true request={request} block={EDITED_BLOCK}"
        )),
        Err(error) => replay.finish(Err(error)),
    }
}

fn check_dispatch(
    replay: &mut ScreenReplayProbe,
    request: RequestId,
    command: &TranslationWorkerCommand,
) -> Result<(), String> {
    let scenario = replay
        .archive_source_edit
        .as_mut()
        .ok_or("missing source edit state")?;
    let expected = scenario
        .expected_input
        .as_ref()
        .ok_or("unexpected dispatch before source edit")?;
    let TranslationWorkerCommand::TranslateBlocks {
        request_id,
        base_revision,
        blocks,
        source_language,
        target_language,
        context,
        ..
    } = command
    else {
        return Err("source correction did not dispatch TranslateBlocks".into());
    };
    if !matches!(scenario.phase, Phase::Saving)
        || *request_id != request
        || request == scenario.capture
        || *base_revision != EDIT_REVISION
        || (*source_language, *target_language) != (Some(DIRECTION.0), Some(DIRECTION.1))
        || blocks.as_slice() != std::slice::from_ref(expected)
        || !context
            .nearby_text
            .as_deref()
            .is_some_and(|text| text.contains(CORRECTION) && !text.contains(TYPO))
    {
        return Err("accepted source edit must dispatch one corrected block with its original geometry and EN → RU".into());
    }
    let record = serde_json::json!({
        "capture_id": scenario.capture, "request_id": request, "base_revision": base_revision,
        "source_language": source_language, "target_language": target_language, "blocks": blocks,
    });
    let file = File::create_new(replay.output.join("archive-source-edit-dispatch.json"))
        .map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(file, &record).map_err(|error| error.to_string())?;
    replay.request_id = Some(request);
    scenario.phase = Phase::Translating(request);
    Ok(())
}

fn ready_slot(runtime: &RuntimeUi, request: RequestId) -> Option<ScreenResultWindowSlot> {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request)?;
    (slot.is_presented() && slot.window.get_prepared() && !slot.window.get_screen_translating())
        .then_some(slot)
}

fn verified_snapshot(
    runtime: &RuntimeUi,
    replay: &ScreenReplayProbe,
    capture: RequestId,
    request: RequestId,
    revision: u64,
    slot: &ScreenResultWindowSlot,
) -> Result<ScreenResultSnapshot, String> {
    let (snapshot, source, target) = runtime
        .screen_translation
        .borrow()
        .result_snapshot(request)
        .map_err(|error| format!("source edit result unavailable: {error:?}"))?;
    let fixture = replay
        .capture
        .crop(replay.rect)
        .map_err(|error| error.to_string())?;
    let rows = slot.window.get_screen_blocks();
    if (source, target) != DIRECTION
        || snapshot.capture_id != capture
        || snapshot.request_id != request
        || snapshot.revision != revision
        || snapshot.crop_rect != replay.rect
        || snapshot.blocks.len() != 5
        || snapshot
            .crop
            .as_ref()
            .is_none_or(|crop| crop.pixels != fixture.pixels)
        || rows.row_count() != snapshot.blocks.len()
        || slot.window.get_screen_copy_ready_blocks() != 5
    {
        return Err(
            "source edit changed the capture, pixels, revision, or rendered result count".into(),
        );
    }
    for (index, block) in snapshot.blocks.iter().enumerate() {
        if block.completion != BlockCompletion::Completed
            || block.failure_message.is_some()
            || block.translation.trim().is_empty()
            || rows.row_data(index).is_none_or(|row| {
                row.block_id.as_str() != block.block_id.as_str()
                    || row.source.as_str() != block.source
                    || !row.copy_ready
                    || row.failed
            })
        {
            return Err(format!(
                "archive source edit revision {revision} has an incomplete or inconsistent row {}",
                block.block_id.as_str(),
            ));
        }
    }
    Ok(snapshot)
}

fn as_input(row: &ScreenResultBlockSnapshot) -> ScreenTextBlock {
    ScreenTextBlock {
        block_id: row.block_id.clone(),
        source_text: row.source.clone(),
        bounds: row.bounds,
        quad: row.quad,
        fragments: row.fragments.clone(),
        fragment_quads: row.fragment_quads.clone(),
        confidence_milli: row.confidence_milli,
        ocr_readings_disagree: row.ocr_readings_disagree,
    }
}

fn same_row(row: &ScreenResultBlockSnapshot, original: &ScreenResultBlockSnapshot) -> bool {
    as_input(row) == as_input(original)
        && row.translation == original.translation
        && row.completion == original.completion
        && row.failure_message == original.failure_message
}

fn edit_source(slot: &ScreenResultWindowSlot, corrected: &str) -> Result<(), String> {
    let ui = &slot.window;
    let window = ui.window();
    let size = window.size();
    if window.scale_factor() != 1.0 || size.width != 439 || size.height < 340 {
        return Err("source edit replay needs its stable 96-DPI editor layout".into());
    }
    // Match the panel and source field positions in ScreenImageResult. The
    // click and key events go only to this Slint window, with no Windows input.
    let content_height = size.height as f32 - 38.0 - ui.get_screen_notice_height();
    let panel_height = 282.0_f32.min(content_height - 16.0);
    let x = ui
        .get_screen_editor_panel_x()
        .clamp(8.0, size.width as f32 - 330.0 - 8.0);
    let y = ui
        .get_screen_editor_panel_y()
        .clamp(8.0, content_height - panel_height - 8.0);
    let position = LogicalPosition::new(x + 26.0, 38.0 + y + 65.0);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    shortcut(window, "a".into());
    key(window, corrected.into());
    if ui.get_screen_editor_original().as_str() != corrected
        || ui.get_screen_editor_translation() != ui.get_screen_editor_baseline()
    {
        return Err("Slint source field did not accept exactly the correction".into());
    }
    shortcut(window, Key::Return.into());
    Ok(())
}

fn shortcut(window: &Window, value: SharedString) {
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    key(window, value);
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
}

fn key(window: &Window, text: SharedString) {
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}
