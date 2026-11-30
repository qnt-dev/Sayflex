//! Check that the editor reopens a manual translation after an archived retry fails.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use rust_protocol::{BlockCompletion, RequestId, TranslationWorkerCommand, TranslationWorkerEvent};

use super::FailureReplay;
use crate::{
    RuntimeUi,
    screen_replay::{
        ReplayPhase, ScreenReplayProbe, TERMINAL_EDITOR_BLOCK, terminal_failure_index,
    },
    screen_result_window::ScreenResultWindowSlot,
};

const EDITED_BLOCK: &str = "screen-block-0000";
const MANUAL_TEXT: &str = "Поправка пользователя";

impl ScreenReplayProbe {
    pub(crate) fn observe_manual_retry_dispatch(
        &mut self,
        request: RequestId,
        command: &TranslationWorkerCommand,
    ) -> bool {
        let Some(FailureReplay::ManualArchiveRetry { capture }) = self.failure_replay else {
            return false;
        };
        match command {
            TranslationWorkerCommand::TranslateBlocks { blocks, .. }
                if request != capture
                    && self.request_id.is_none()
                    && matches!(self.phase, ReplayPhase::HoldingResult { .. })
                    && matches!(blocks.as_slice(), [block] if block.block_id.as_str() == TERMINAL_EDITOR_BLOCK) =>
            {
                self.request_id = Some(request);
                self.record(format!("manual_archive_retry_dispatched=true capture={capture} request={request} block={TERMINAL_EDITOR_BLOCK}"));
            }
            _ => self.finish(Err(
                "archive retry did not dispatch exactly the unfinished block".into(),
            )),
        }
        true
    }

    pub(crate) fn intercept_manual_retry_event(
        &mut self,
        event: &mut TranslationWorkerEvent,
    ) -> bool {
        if !matches!(
            self.failure_replay,
            Some(FailureReplay::ManualArchiveRetry { .. })
        ) {
            return false;
        }
        match event {
            TranslationWorkerEvent::ScreenBlockPartial { request_id, .. }
                if self.request_id == Some(*request_id) =>
            {
                true
            }
            TranslationWorkerEvent::ScreenBlocksCompleted {
                request_id, blocks, ..
            } if self.request_id == Some(*request_id) => {
                let [row] = blocks.as_mut_slice() else {
                    self.finish(Err(
                        "archive retry returned more or fewer than one block".into()
                    ));
                    return true;
                };
                if row.block_id.as_str() != TERMINAL_EDITOR_BLOCK
                    || row.completion != BlockCompletion::Completed
                {
                    self.finish(Err("archive retry did not return the expected block before its controlled failure".into()));
                    return true;
                }
                row.completion = BlockCompletion::Failed;
                row.translated_text.clear();
                row.failure_message = Some("operation_deadline".into());
                self.record(format!("manual_archive_retry_failure=true request={request_id} block={TERMINAL_EDITOR_BLOCK}"));
                false
            }
            _ => false,
        }
    }
}

pub(super) fn drive(capture: RequestId, runtime: &RuntimeUi, probe: &RefCell<ScreenReplayProbe>) {
    let mut replay = probe.borrow_mut();
    if replay.final_result.is_some() {
        return;
    }
    if replay.started.elapsed() >= Duration::from_secs(45) {
        let phase = replay.phase;
        replay.finish(Err(format!("archive editor replay timed out in {phase:?}")));
        return;
    }
    match replay.phase {
        ReplayPhase::Ready => {
            if !runtime.state.borrow().translation_path_ready() {
                return;
            }
            let Some(settings) = runtime.settings.upgrade() else {
                return;
            };
            if runtime
                .screen_translation
                .borrow()
                .display_snapshot(capture)
                .is_ok()
            {
                replay.finish(Err("archive replay already has a live document".into()));
                return;
            }
            replay.phase = ReplayPhase::Awaiting(Instant::now());
            drop(replay);
            settings.invoke_open_latest_screen_translation();
        }
        ReplayPhase::Awaiting(_) => {
            let Some(slot) = ready_slot(runtime, capture) else {
                return;
            };
            if let Err(error) = check_archive(capture, &slot, runtime, &replay) {
                replay.finish(Err(error));
                return;
            }
            replay.record(format!(
                "manual_archive_opened=true capture={capture} hwnd={}",
                slot.handle()
            ));
            replay.phase = ReplayPhase::HoldingResult {
                since: Instant::now(),
                handle: slot.handle(),
            };
            drop(replay);
            slot.window.invoke_screen_translation_retry_requested();
        }
        ReplayPhase::HoldingResult {
            handle: old_handle, ..
        } => {
            let Some(request) = replay.request_id else {
                return;
            };
            let Some(slot) = ready_slot(runtime, request) else {
                return;
            };
            if slot.handle() == old_handle
                || runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(capture)
                    .is_some()
            {
                return;
            }
            match check_archive(capture, &slot, runtime, &replay) {
                Ok((block_index, _)) => {
                    replay.phase = ReplayPhase::CheckingTerminalEditor {
                        since: Instant::now(),
                        handle: slot.handle(),
                        block_index,
                    };
                    drop(replay);
                    slot.window.invoke_screen_block_edit_requested(block_index);
                }
                Err(error) => replay.finish(Err(error)),
            }
        }
        ReplayPhase::CheckingTerminalEditor {
            handle,
            block_index,
            ..
        } => {
            let Some(slot) = runtime
                .screen_result_windows
                .borrow()
                .slot_by_handle(handle)
            else {
                return;
            };
            let window = &slot.window;
            if !window.get_screen_editor_visible() {
                return;
            }
            let result =
                check_archive(capture, &slot, runtime, &replay).and_then(|(index, revision)| {
                    let active = runtime.active_screen_editor.borrow();
                    let editor = active
                        .as_ref()
                        .ok_or("the restored editor has no live draft")?;
                    let key = editor.state.key();
                    if block_index != index
                        || window.get_screen_selected_block() != index
                        || editor.block_index != index
                        || editor.host_window_handle != handle
                        || key.request_id != slot.request_id()
                        || key.block_id.as_str() != EDITED_BLOCK
                        || key.revision != revision
                        || window.get_screen_editor_baseline().as_str() != MANUAL_TEXT
                        || window.get_screen_editor_translation().as_str() != MANUAL_TEXT
                        || editor.state.translation() != MANUAL_TEXT
                    {
                        return Err(
                            "reopened editor lost the manual translation or its revision".into(),
                        );
                    }
                    Ok(())
                });
            if result.is_ok() {
                replay.record(format!("manual_archive_editor_verified=true capture={capture} request={} hwnd={handle} edited_block={EDITED_BLOCK} failed_block={TERMINAL_EDITOR_BLOCK}", slot.request_id()));
            }
            replay.finish(result);
        }
        _ => replay.finish(Err("unexpected archive retry state".into())),
    }
}

fn ready_slot(runtime: &RuntimeUi, request: RequestId) -> Option<ScreenResultWindowSlot> {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request)?;
    (slot.is_presented() && slot.window.get_prepared() && !slot.window.get_screen_translating())
        .then_some(slot)
}

fn check_archive(
    capture: RequestId,
    slot: &ScreenResultWindowSlot,
    runtime: &RuntimeUi,
    replay: &ScreenReplayProbe,
) -> Result<(i32, u64), String> {
    use slint::Model;

    terminal_failure_index(slot)?;
    let (snapshot, _, _) = runtime
        .screen_translation
        .borrow()
        .result_snapshot(slot.request_id())
        .map_err(|error| format!("archive snapshot unavailable: {error:?}"))?;
    let fixture = replay
        .capture
        .crop(replay.rect)
        .map_err(|error| error.to_string())?;
    if snapshot.capture_id != capture
        || snapshot.crop_rect != replay.rect
        || snapshot
            .crop
            .as_ref()
            .is_none_or(|crop| crop.pixels != fixture.pixels)
    {
        return Err("archive retry restored different pixels or capture identity".into());
    }
    let index = snapshot
        .blocks
        .iter()
        .position(|row| {
            row.block_id.as_str() == EDITED_BLOCK && row.copyable_translation() == Some(MANUAL_TEXT)
        })
        .ok_or("manual translation missing from restored document")?;
    if slot
        .window
        .get_screen_blocks()
        .row_data(index)
        .is_none_or(|row| row.translation.as_str() != MANUAL_TEXT)
    {
        return Err("manual translation missing from restored window".into());
    }
    Ok((
        i32::try_from(index).map_err(|_| "editor index out of range")?,
        snapshot.revision,
    ))
}
