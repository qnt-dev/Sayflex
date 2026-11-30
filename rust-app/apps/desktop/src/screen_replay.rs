//! Explicit inspect-only replay of a recorded crop through the production
//! OCR and translation pipeline. The native selection hook is not bypassed in
//! ordinary builds or requests.

use std::{collections::HashMap, fs::File, io::BufReader, path::PathBuf, time::Instant};

use rust_platform_windows::screen_capture::{CapturedOutput, DesktopCapture, Rotation};
use rust_protocol::{
    PhysicalRect, RequestId, ScreenBlockId, ScreenTextBlock, TranslationFailureKind,
    TranslationWorkerEvent,
};
use serde::Deserialize;
use slint::Model;

#[cfg(windows)]
use crate::screen_result_window::ScreenResultWindowSlot;

#[cfg(windows)]
pub(crate) mod archive_source_edit;
mod crash;
mod export;
mod failure;
mod presentation;
#[cfg(windows)]
mod retry_view;
#[cfg(windows)]
mod spaced_paint;
pub(crate) use export::{ExportReplay, ExportReplayAction};
pub(crate) use failure::FailureReplay;
#[cfg(windows)]
pub(crate) use spaced_paint::SpacedPaintAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplayStep {
    Normal,
    SelectionTimeout,
    WorkerFailure,
    CancelAfterDispatch,
    PartialResume,
}

pub(crate) const STEPS: [ReplayStep; 9] = [
    ReplayStep::Normal,
    ReplayStep::Normal,
    ReplayStep::Normal,
    ReplayStep::SelectionTimeout,
    ReplayStep::Normal,
    ReplayStep::WorkerFailure,
    ReplayStep::Normal,
    ReplayStep::CancelAfterDispatch,
    ReplayStep::Normal,
];
const NORMAL_REPEAT_STEPS: [ReplayStep; 2] = [ReplayStep::Normal, ReplayStep::Normal];

#[derive(Default)]
pub(crate) struct PartialResume {
    crash: Option<crash::CrashStage>,
    original: Option<RequestId>,
    input: Vec<ScreenBlockId>,
    source_text: HashMap<ScreenBlockId, String>,
    first: Option<(ScreenBlockId, String)>,
    before_close: Option<crate::screen_result::ScreenResultSnapshot>,
    restoring: bool,
    retry_started: bool,
    retry: Option<RequestId>,
    worker_tail: Option<String>,
    pub(crate) deferred: Vec<TranslationWorkerEvent>,
    #[cfg(windows)]
    retry_view_configured: bool,
    #[cfg(windows)]
    retry_view: Option<retry_view::RetryView>,
}

pub(crate) enum ResumeAction {
    AwaitExternalStop,
    CloseAndOpen(u64),
    Retry(u64),
    #[cfg(windows)]
    RetryRevealVerified,
    Finished,
}

impl PartialResume {
    #[cfg(windows)]
    pub(crate) fn confirm_retry_waiting(&self, runtime: &crate::RuntimeUi) -> Result<bool, String> {
        if let Some(view) = self.retry_view.as_ref() {
            view.confirm_waiting(runtime)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn take_stale_events(&mut self) -> Result<Vec<TranslationWorkerEvent>, String> {
        self.retry
            .ok_or("Retry did not dispatch a new worker request")?;
        Ok(std::mem::take(&mut self.deferred))
    }

    pub(crate) fn dispatched(
        &mut self,
        id: RequestId,
        blocks: &[ScreenTextBlock],
    ) -> Result<String, String> {
        let ids = blocks
            .iter()
            .map(|b| b.block_id.clone())
            .collect::<Vec<_>>();
        if self.original.is_none() && ids.len() >= 2 {
            self.original = Some(id);
            self.input = ids;
            self.source_text = blocks
                .iter()
                .map(|block| (block.block_id.clone(), block.source_text.clone()))
                .collect();
            return Ok(format!("original={id} dispatched_ids={:?}", self.input));
        }
        let (accepted, _) = self
            .first
            .as_ref()
            .ok_or("expected at least two original input blocks")?;
        if !self.retry_started
            || self.original == Some(id)
            || self.retry.is_some()
            || !self
                .input
                .iter()
                .filter(|row| *row != accepted)
                .eq(ids.iter())
        {
            return Err(format!(
                "unexpected retry dispatch request={id} ids={ids:?}"
            ));
        }
        self.retry = Some(id);
        Ok(format!(
            "retry={id} dispatched_ids={ids:?} accepted_id_excluded=true"
        ))
    }

    // Delay delivery at the desktop boundary. Keep the real worker events and
    // send them through the ordinary handler after the old document is closed.
    pub(crate) fn should_defer(&mut self, event: &TranslationWorkerEvent) -> bool {
        match event {
            TranslationWorkerEvent::ScreenBlockPartial {
                request_id,
                block_id,
                translated_text,
                ..
            } if self.original == Some(*request_id) && !self.retry_started => {
                // A copied heading or a change in spacing is not evidence
                // that a translated line survived closing and reopening.
                if self.first.is_some()
                    || self.source_text.get(block_id).is_none_or(|source| {
                        source
                            .split_whitespace()
                            .eq(translated_text.split_whitespace())
                    })
                {
                    return true;
                }
                self.first = Some((block_id.clone(), translated_text.clone()));
            }
            TranslationWorkerEvent::ScreenBlocksCompleted { request_id, .. }
                if self.original == Some(*request_id) && !self.retry_started =>
            {
                return true;
            }
            TranslationWorkerEvent::ScreenBlocksCompleted {
                request_id, blocks, ..
            } if self.retry == Some(*request_id) => {
                self.worker_tail = blocks
                    .iter()
                    .find(|row| {
                        self.input.last() == Some(&row.block_id)
                            && row.completion == rust_protocol::BlockCompletion::Completed
                    })
                    .map(|row| row.translated_text.clone());
            }
            _ => {}
        }
        false
    }

    pub(crate) fn poll(
        &mut self,
        runtime: &crate::RuntimeUi,
    ) -> Result<Option<(ResumeAction, String)>, String> {
        let Some(original) = self.original else {
            return Ok(None);
        };
        if matches!(self.crash, Some(crash::CrashStage::Held)) {
            return Ok(None);
        }
        if self.first.is_none() && self.reopening_capture().is_none() {
            if matches!(
                self.deferred.last(),
                Some(TranslationWorkerEvent::ScreenBlocksCompleted { .. })
            ) {
                return Err("original worker finished without a changed translated row".into());
            }
            return Ok(None);
        }
        let id = self.retry.unwrap_or(original);
        let Some(slot) = runtime.screen_result_windows.borrow().slot_for_request(id) else {
            return Ok(None);
        };
        if !slot.window.get_prepared() || slot.handle() == 0 {
            return Ok(None);
        }
        #[cfg(windows)]
        if rust_platform_windows::visible_overlay_bounds(slot.handle())?.is_none() {
            return Ok(None);
        }
        let done = self.retry.is_some();
        #[cfg(windows)]
        if done && let Some(view) = self.retry_view.take() {
            return Ok(Some((
                ResumeAction::RetryRevealVerified,
                view.confirm_revealed(&slot)?,
            )));
        }
        if done && slot.window.get_screen_translating() {
            return Ok(None);
        }
        if !self.restoring && self.deferred.is_empty() {
            return Ok(None);
        }
        let snapshot = runtime
            .screen_translation
            .borrow()
            .display_snapshot(id)
            .map_err(|error| format!("cannot inspect request={id}: {error:?}"))?;
        if self.first.is_none()
            && let Some(crash::CrashStage::Reopen(witness)) = &self.crash
        {
            self.first = Some(witness.verify_restored(&snapshot)?);
        }
        let (accepted_id, text) = self
            .first
            .as_ref()
            .ok_or("no original partial to preserve")?;
        if snapshot.capture_id != original
            || snapshot.request_id != id
            || !snapshot
                .blocks
                .iter()
                .map(|b| &b.block_id)
                .eq(self.input.iter())
            || self.input.last() == Some(accepted_id)
        {
            return Err(format!(
                "capture, block order, or unfinished tail mismatch for request={id}"
            ));
        }
        let accepted = snapshot
            .blocks
            .iter()
            .find(|b| &b.block_id == accepted_id)
            .and_then(|b| b.copyable_translation());
        let count = snapshot
            .blocks
            .iter()
            .filter(|b| b.copyable_translation().is_some())
            .count();
        let overlay = slot.window.get_screen_blocks();
        let ui_matches = overlay.row_count() == snapshot.blocks.len()
            && snapshot.blocks.iter().enumerate().all(|(index, block)| {
                overlay.row_data(index).is_some_and(|ui| {
                    ui.block_id.as_str() == block.block_id.as_str()
                        && ui.copy_ready == block.copyable_translation().is_some()
                })
            });
        let expected_ready = if done { self.input.len() } else { 1 };
        if accepted != Some(text.as_str())
            || !ui_matches
            || count != expected_ready
            || slot.window.get_screen_copy_ready_blocks() != count as i32
        {
            return Err(format!(
                "request={id} did not preserve the accepted row or ready count={count}"
            ));
        }
        if let Some(saved) = &self.before_close {
            if saved.crop_rect != snapshot.crop_rect
                || saved.created_unix_ms != snapshot.created_unix_ms
                || !saved
                    .crop
                    .as_ref()
                    .zip(snapshot.crop.as_ref())
                    .is_some_and(|(a, b)| a.pixels == b.pixels)
                || !saved.blocks.iter().zip(&snapshot.blocks).all(|(a, b)| {
                    a.source == b.source
                        && a.bounds == b.bounds
                        && a.fragments == b.fragments
                        && a.quad == b.quad
                        && a.fragment_quads == b.fragment_quads
                        && a.confidence_milli == b.confidence_milli
                        && a.ocr_readings_disagree == b.ocr_readings_disagree
                })
            {
                return Err(format!(
                    "request={id} restored different pixels or OCR rows"
                ));
            }
        }
        if !self.restoring {
            if !slot.window.get_screen_translating() {
                return Err("result became terminal before dismissal".into());
            }
            if let Some(crash::CrashStage::Produce(path)) = &self.crash {
                crash::Witness::write(path, &snapshot, accepted_id, text)?;
                self.crash = Some(crash::CrashStage::Held);
                return Ok(Some((
                    ResumeAction::AwaitExternalStop,
                    format!(
                        "crash_partial_visible request={original} hwnd={} ready=1 source_changed=true translating=true",
                        slot.handle()
                    ),
                )));
            }
            self.before_close = Some(snapshot);
            self.restoring = true;
            return Ok(Some((
                ResumeAction::CloseAndOpen(slot.handle()),
                format!(
                    "partial_visible request={original} hwnd={} accepted_id={accepted_id:?} ready=1 source_changed=true deferred_events={}",
                    slot.handle(),
                    self.deferred.len()
                ),
            )));
        }
        if !self.retry_started {
            if slot.window.get_screen_translating()
                || !slot.window.get_screen_translation_retry_enabled()
            {
                return Err("restored partial result did not offer Retry".into());
            }
            #[cfg(windows)]
            if std::env::var_os("SAYFLEX_SCREEN_REPLAY_RETRY_VIEW").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                if !self.retry_view_configured {
                    retry_view::RetryView::configure(&slot, runtime)?;
                    self.retry_view_configured = true;
                    return Ok(None);
                }
                self.retry_view = Some(retry_view::RetryView::observe(&slot)?);
            }
            self.retry_started = true;
            return Ok(Some((
                ResumeAction::Retry(slot.handle()),
                format!(
                    "restored request={original} accepted_text_equal=true pixels_equal=true ocr_equal=true retry_enabled=true"
                ),
            )));
        }
        if done {
            let tail = snapshot
                .blocks
                .last()
                .and_then(|b| b.copyable_translation());
            if tail.is_none() || tail != self.worker_tail.as_deref() {
                return Err(format!("retry={id} did not display the real worker tail"));
            }
            return Ok(Some((
                ResumeAction::Finished,
                format!(
                    "retry={id} completed_blocks={count} accepted_text_equal=true tail_id={:?} worker_tail_equal=true",
                    self.input.last().unwrap()
                ),
            )));
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ReplayPhase {
    Ready,
    Awaiting(Instant),
    RestoredAfterTimeout(Instant),
    HoldingResult {
        since: Instant,
        handle: u64,
    },
    #[cfg(windows)]
    CheckingTerminalEditor {
        since: Instant,
        handle: u64,
        block_index: i32,
    },
    Closing(Instant),
    CancelClosing(Instant),
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct PresentedResult {
    handle: u64,
    bounds: [i32; 4],
    crop_size: [f32; 2],
}

const TERMINAL_EDITOR_BLOCK: &str = "screen-block-0002";

pub(crate) struct ScreenReplayProbe {
    #[cfg(windows)]
    pub(crate) archive_source_edit: Option<archive_source_edit::ArchiveSourceEdit>,
    terminal_editor: bool,
    #[cfg(windows)]
    spaced_paint: Option<spaced_paint::SpacedPaintReplay>,
    #[cfg(windows)]
    presented_result: Option<PresentedResult>,
    #[cfg(windows)]
    last_result_state: Option<(bool, i32)>,
    pub(crate) capture: DesktopCapture,
    pub(crate) rect: PhysicalRect,
    pub(crate) restored_request_id: Option<RequestId>,
    pub(crate) output: PathBuf,
    pub(crate) started: Instant,
    pub(crate) index: usize,
    pub(crate) normal_repeat_only: bool,
    pub(crate) partial_resume: Option<PartialResume>,
    pub(crate) export: Option<ExportReplay>,
    pub(crate) failure_replay: Option<FailureReplay>,
    presentation: Option<presentation::PresentationReplay>,
    pub(crate) request_id: Option<RequestId>,
    pub(crate) phase: ReplayPhase,
    pub(crate) completed: bool,
    pub(crate) translation_dispatched: bool,
    pub(crate) cancel_ack: bool,
    pub(crate) failure_kind: Option<TranslationFailureKind>,
    pub(crate) loaded_model_id: Option<String>,
    pub(crate) cancelled_request_ids: Vec<RequestId>,
    pub(crate) failure: Option<String>,
    pub(crate) lines: Vec<String>,
    pub(crate) final_result: Option<Result<(), String>>,
}

#[derive(Deserialize)]
struct CropMetadata {
    request_id: RequestId,
    crop_x: i32,
    crop_y: i32,
    width: u32,
    height: u32,
}

impl ScreenReplayProbe {
    pub(crate) fn load_from_environment() -> Result<Self, String> {
        let png = std::env::var_os("SAYFLEX_SCREEN_REPLAY_PNG")
            .map(PathBuf::from)
            .ok_or("SAYFLEX_SCREEN_REPLAY_PNG is required")?;
        let metadata = std::env::var_os("SAYFLEX_SCREEN_REPLAY_METADATA")
            .map(PathBuf::from)
            .ok_or("SAYFLEX_SCREEN_REPLAY_METADATA is required")?;
        let output = std::env::var_os("SAYFLEX_SCREEN_REPLAY_OUTPUT")
            .map(PathBuf::from)
            .ok_or("SAYFLEX_SCREEN_REPLAY_OUTPUT is required")?;
        std::fs::create_dir_all(&output).map_err(|error| error.to_string())?;

        let metadata: CropMetadata =
            serde_json::from_reader(File::open(&metadata).map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        let decoder = png::Decoder::new(BufReader::new(
            File::open(&png).map_err(|error| error.to_string())?,
        ));
        let mut reader = decoder.read_info().map_err(|error| error.to_string())?;
        let mut pixels = vec![0; reader.output_buffer_size().ok_or("PNG buffer too large")?];
        let info = reader
            .next_frame(&mut pixels)
            .map_err(|error| error.to_string())?;
        if info.color_type != png::ColorType::Rgba
            || info.bit_depth != png::BitDepth::Eight
            || info.width != metadata.width
            || info.height != metadata.height
        {
            return Err("replay PNG must be RGBA8 and match its recorded crop metadata".into());
        }
        pixels.truncate(info.buffer_size());
        let rect = PhysicalRect {
            x: metadata.crop_x,
            y: metadata.crop_y,
            width: metadata.width,
            height: metadata.height,
        };
        let stride = rect
            .width
            .checked_mul(4)
            .ok_or("replay crop stride overflow")?;
        let output_frame = CapturedOutput::try_new(rect, Rotation::Identity, 1_000, stride, pixels)
            .map_err(|error| error.to_string())?;
        let capture =
            DesktopCapture::try_new(1, vec![output_frame]).map_err(|error| error.to_string())?;
        let partial_resume = PartialResume::from_environment(&output)?;
        let failure_replay = FailureReplay::from_environment(metadata.request_id)?;
        let export = ExportReplay::from_environment();
        let validate_export_presentation = export
            .as_ref()
            .is_some_and(|replay| replay.holds_partial_result() || replay.checks_terminal_result());
        let terminal_editor = std::env::var_os("SAYFLEX_SCREEN_REPLAY_EDITOR_TERMINAL").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let spaced_paint = std::env::var_os("SAYFLEX_SCREEN_REPLAY_SPACED_FRAMES").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let normal_repeat_only = std::env::var_os("SAYFLEX_SCREEN_REPLAY_NORMAL_ONLY").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let validate_partial = std::env::var_os("SAYFLEX_SCREEN_REPLAY_VALIDATE_PARTIAL")
            .as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let archive_source_edit = std::env::var_os("SAYFLEX_SCREEN_REPLAY_ARCHIVE_SOURCE_EDIT")
            .as_deref()
            == Some(std::ffi::OsStr::new("1"));
        if archive_source_edit
            && (!cfg!(windows)
                || terminal_editor
                || spaced_paint
                || normal_repeat_only
                || validate_partial
                || partial_resume.is_some()
                || failure_replay.is_some()
                || export.is_some()
                || (rect.x, rect.y, rect.width, rect.height) != (100, 120, 439, 222)
                || std::env::var_os("SAYFLEX_SCREEN_REPLAY_RETAIN_CAPTURES").as_deref()
                    != Some(std::ffi::OsStr::new("1")))
        {
            return Err(
                "archive source edit replay needs the retained English review on Windows".into(),
            );
        }
        if terminal_editor
            && (!cfg!(windows)
                || !normal_repeat_only
                || !validate_partial
                || partial_resume.is_some()
                || failure_replay.is_some()
                || export.is_some())
        {
            return Err(
                "terminal editor replay needs normal-only Windows replay with partial validation"
                    .into(),
            );
        }
        if spaced_paint
            && (!cfg!(windows)
                || !normal_repeat_only
                || !validate_partial
                || terminal_editor
                || partial_resume.is_some()
                || failure_replay.is_some()
                || export.is_some()
                || (rect.width, rect.height) != (520, 222))
        {
            return Err(
                "spaced paint replay needs the five-line Windows crop and partial validation"
                    .into(),
            );
        }
        Ok(Self {
            #[cfg(windows)]
            archive_source_edit: archive_source_edit
                .then(|| archive_source_edit::ArchiveSourceEdit::new(metadata.request_id)),
            terminal_editor,
            #[cfg(windows)]
            spaced_paint: spaced_paint.then(spaced_paint::SpacedPaintReplay::default),
            #[cfg(windows)]
            presented_result: None,
            #[cfg(windows)]
            last_result_state: None,
            capture,
            rect,
            restored_request_id: None,
            output,
            started: Instant::now(),
            index: 0,
            normal_repeat_only,
            partial_resume,
            failure_replay,
            presentation: (validate_export_presentation || validate_partial)
                .then(presentation::PresentationReplay::default),
            export,
            request_id: None,
            phase: ReplayPhase::Ready,
            completed: false,
            translation_dispatched: false,
            cancel_ack: false,
            failure_kind: None,
            loaded_model_id: None,
            cancelled_request_ids: Vec::new(),
            failure: None,
            lines: vec![format!(
                "inspect replay recorded_request={} crop={}x{} at {},{}; native selection and DXGI capture not exercised",
                metadata.request_id, rect.width, rect.height, rect.x, rect.y
            )],
            final_result: None,
        })
    }

    pub(crate) fn step(&self) -> Option<ReplayStep> {
        if self.partial_resume.is_some() {
            (self.index == 0).then_some(ReplayStep::PartialResume)
        } else if self.export.is_some() {
            (self.index == 0).then_some(ReplayStep::Normal)
        } else if self.normal_repeat_only {
            NORMAL_REPEAT_STEPS.get(self.index).copied()
        } else {
            STEPS.get(self.index).copied()
        }
    }

    pub(crate) fn record(&mut self, message: impl Into<String>) {
        let message = message.into();
        rust_app_core::diagnostics::log_line(&format!("screen_replay {message}"));
        self.lines.push(message);
    }

    #[cfg(windows)]
    pub(crate) fn reset_result_observations(&mut self) {
        self.presented_result = None;
        self.last_result_state = None;
        if let Some(presentation) = self.presentation.as_mut() {
            *presentation = presentation::PresentationReplay::default();
        }
        if let Some(spaced) = self.spaced_paint.as_mut() {
            *spaced = spaced_paint::SpacedPaintReplay::default();
        }
    }

    #[cfg(windows)]
    pub(crate) fn checks_spaced_paint(&self) -> bool {
        self.spaced_paint.is_some()
    }

    #[cfg(windows)]
    pub(crate) fn poll_spaced_paint(
        &mut self,
        slot: &ScreenResultWindowSlot,
    ) -> Result<SpacedPaintAction, String> {
        if !self.visible_result_seen() {
            return Ok(SpacedPaintAction::Wait);
        }
        let step = self.index + 1;
        if self
            .spaced_paint
            .as_ref()
            .is_some_and(spaced_paint::SpacedPaintReplay::needs_events)
        {
            let Some(events) = self.release_after_partial_frame()? else {
                return Ok(SpacedPaintAction::Wait);
            };
            self.spaced_paint
                .as_mut()
                .expect("spaced paint mode")
                .set_events(events, step)?;
        }
        let (action, receipt) = self
            .spaced_paint
            .as_mut()
            .expect("spaced paint mode")
            .poll(slot, &self.output, step, self.completed)?;
        if let Some(receipt) = receipt {
            self.record(receipt);
        }
        if matches!(action, SpacedPaintAction::Complete) {
            self.record(format!("spaced_frames_verified=true step={step}"));
        }
        Ok(action)
    }

    pub(crate) fn checks_terminal_editor(&self) -> bool {
        self.terminal_editor && self.index == 1
    }

    fn selected_failure(&self) -> Option<&'static str> {
        (self.checks_terminal_editor()
            || self
                .export
                .as_ref()
                .is_some_and(ExportReplay::checks_terminal_result))
        .then_some(TERMINAL_EDITOR_BLOCK)
    }

    pub(crate) fn defer_presentation_event(&mut self, event: &TranslationWorkerEvent) -> bool {
        let request = match event {
            TranslationWorkerEvent::ScreenBlockPartial { request_id, .. }
            | TranslationWorkerEvent::ScreenBlocksCompleted { request_id, .. } => request_id,
            _ => return false,
        };
        let selected_failure = self.selected_failure();
        self.request_id == Some(*request)
            && self.step() == Some(ReplayStep::Normal)
            && self
                .presentation
                .as_mut()
                .is_some_and(|probe| probe.hold(event, selected_failure))
    }

    pub(crate) fn release_after_partial_frame(
        &mut self,
    ) -> Result<Option<Vec<TranslationWorkerEvent>>, String> {
        #[cfg(windows)]
        let selected_failure = self.selected_failure();
        #[cfg(windows)]
        if matches!(self.last_result_state, Some((true, ready)) if ready > 0)
            && let Some(replay) = self.presentation.as_mut()
        {
            let controlled_failure = self.index == 1 || selected_failure.is_some();
            let events = replay.release(controlled_failure, selected_failure)?;
            if let Some(events) = events.as_ref() {
                let terminal = if self.checks_spaced_paint() {
                    "terminal_queued"
                } else {
                    "terminal_delivery"
                };
                self.record(format!(
                    "partial_frame_observed=true {terminal}=true controlled_row_failure={controlled_failure} deferred_events={}",
                    events.len(),
                ));
            }
            return Ok(events);
        }
        Ok(None)
    }

    #[cfg(windows)]
    pub(crate) fn terminal_editor_target(
        &self,
        slot: &ScreenResultWindowSlot,
    ) -> Result<i32, String> {
        if !self.completed || slot.window.get_screen_editor_visible() {
            return Err("result is not ready to open the terminal editor".into());
        }
        let index = terminal_failure_index(slot)?;
        export::save_result_frame(slot, &self.output.join("before-terminal-editor.png"), false)?;
        i32::try_from(index).map_err(|_| "terminal editor block index overflow".into())
    }

    #[cfg(windows)]
    pub(crate) fn verify_terminal_editor(
        &mut self,
        slot: &ScreenResultWindowSlot,
        block_index: i32,
    ) -> Result<bool, String> {
        use slint::Model;

        let window = &slot.window;
        if !window.get_screen_editor_visible() {
            return Ok(false);
        }
        let rows = window.get_screen_blocks();
        let row = rows
            .row_data(block_index as usize)
            .ok_or("failed row disappeared while opening the editor")?;
        if self.request_id != Some(slot.request_id())
            || rust_platform_windows::visible_overlay_bounds(slot.handle())?.is_none()
            || window.get_screen_selected_block() != block_index
            || row.block_id.as_str() != TERMINAL_EDITOR_BLOCK
            || !row.failed
            || window.get_screen_copy_ready_blocks() != 4
            || window.get_screen_editor_original() != row.source
            || !window.get_screen_editor_translation().is_empty()
            || window.get_screen_editor_direction().as_str() != "EN → RU"
            || RequestId::parse(window.get_screen_editor_session_id().as_str()).is_none()
        {
            return Err(
                "the visible editor did not preserve the failed row and the completed text".into(),
            );
        }
        if !export::save_result_frame(slot, &self.output.join("terminal-editor.png"), true)? {
            return Ok(false);
        }
        self.record(format!(
            "terminal_editor_verified=true request={} hwnd={} block={} ready_blocks=4 failed_blocks=1",
            slot.request_id(), slot.handle(), row.block_id,
        ));
        Ok(true)
    }

    #[cfg(windows)]
    pub(crate) fn visible_result_seen(&self) -> bool {
        self.presented_result.is_some()
    }

    #[cfg(windows)]
    pub(crate) fn observe_result_window(&mut self, slot: &ScreenResultWindowSlot) {
        if self.final_result.is_some()
            || self.request_id != Some(slot.request_id())
            || self.step() != Some(ReplayStep::Normal)
            || !matches!(
                self.phase,
                ReplayPhase::Awaiting(_) | ReplayPhase::HoldingResult { .. }
            )
        {
            return;
        }
        if self.presented_result.is_none() && !slot.window.get_prepared() {
            // Winit can report a shown HWND while its first frame is still off-screen.
            return;
        }

        let request_id = slot.request_id();
        let handle = slot.handle();
        let bounds = match rust_platform_windows::visible_overlay_bounds(handle) {
            Ok(bounds) => bounds,
            Err(error) => {
                self.finish(Err(format!(
                    "request={request_id} could not observe result window: {error}"
                )));
                return;
            }
        };
        let visible = bounds.is_some();
        if !visible && self.presented_result.is_none() {
            // The first frame has not been handed to the compositor yet.
            return;
        }
        let observation = PresentedResult {
            handle,
            bounds: bounds.unwrap_or_default(),
            crop_size: [
                slot.window.get_screen_image_content_width(),
                slot.window.get_screen_image_content_height(),
            ],
        };
        if let Some(previous) = self.presented_result
            && (!visible || observation != previous)
        {
            self.finish(Err(format!(
                "request={request_id} visible result changed: visible={visible} before={previous:?} after={observation:?}"
            )));
            return;
        }
        self.presented_result = Some(observation);
        let translating = slot.window.get_screen_translating();
        let ready = slot.window.get_screen_copy_ready_blocks();
        if self.last_result_state.replace((translating, ready)) != Some((translating, ready)) {
            let elapsed = self.started.elapsed().as_millis();
            self.record(format!(
                "request={request_id} elapsed_ms={elapsed} visible_result={observation:?} translating={translating} copy_ready={ready}"
            ));
        }
    }

    pub(crate) fn begin_cancel(&mut self, request_id: RequestId) {
        if !self.cancelled_request_ids.contains(&request_id) {
            self.cancelled_request_ids.push(request_id);
        }
    }

    pub(crate) fn observe_raw_screen_completion(&mut self, request_id: RequestId) {
        if self.cancelled_request_ids.contains(&request_id) {
            self.finish(Err(format!(
                "cancelled request={request_id} received late ScreenBlocksCompleted"
            )));
        }
    }

    pub(crate) fn finish(&mut self, result: Result<(), String>) {
        if self.final_result.is_some() {
            return;
        }
        self.record(format!("finished result={result:?}"));
        let receipt = self.output.join("replay-receipt.txt");
        if let Err(error) = std::fs::write(&receipt, self.lines.join("\n") + "\n") {
            self.final_result = Some(Err(format!("could not write replay receipt: {error}")));
        } else {
            self.final_result = Some(result);
        }
        let _ = slint::quit_event_loop();
    }
}

#[cfg(windows)]
fn terminal_failure_index(slot: &ScreenResultWindowSlot) -> Result<usize, String> {
    use slint::Model;

    let window = &slot.window;
    let rows = window.get_screen_blocks();
    if window.get_screen_translating()
        || rows.row_count() != 5
        || window.get_screen_failed_blocks() != 1
        || window.get_screen_copy_ready_blocks() != 4
    {
        return Err("replay did not reach the expected terminal partial result".into());
    }
    rows.iter()
        .position(|row| {
            row.block_id.as_str() == TERMINAL_EDITOR_BLOCK
                && row.failed
                && row.failure_code.as_str() == "operation_deadline"
                && row.source.as_str().starts_with("Software is downloaded")
        })
        .ok_or_else(|| "terminal replay did not fail the English review body".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_resume_defers_only_followup_rows_of_the_original_attempt() {
        let original = RequestId::new();
        let retry = RequestId::new();
        let mut check = PartialResume {
            original: Some(original),
            source_text: [
                (ScreenBlockId::from("title"), "Описание".to_owned()),
                (ScreenBlockId::from("a"), "Features".to_owned()),
                (ScreenBlockId::from("b"), "Color".to_owned()),
            ]
            .into(),
            ..Default::default()
        };
        let row = |request_id, id: &str, text: &str| TranslationWorkerEvent::ScreenBlockPartial {
            request_id,
            base_revision: 0,
            block_id: ScreenBlockId::from(id),
            translated_text: text.to_owned(),
            direction: None,
        };
        assert!(check.should_defer(&row(original, "title", " Описание ")));
        assert!(check.first.is_none());
        assert!(!check.should_defer(&row(original, "a", "Особенности")));
        assert!(check.should_defer(&row(original, "b", "Цвет")));
        assert!(!check.should_defer(&row(retry, "b", "Цвет")));
        assert!(check.take_stale_events().is_err());
        check.retry_started = true;
        assert!(!check.should_defer(&row(original, "b", "Цвет")));
        assert_eq!(check.first.unwrap().0.as_str(), "a");
    }

    #[test]
    fn raw_completion_between_cancel_dispatch_and_ack_fails_probe() {
        let request_id = RequestId::new();
        let bounds = PhysicalRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let capture = DesktopCapture::try_new(
            1,
            vec![
                CapturedOutput::try_new(bounds, Rotation::Identity, 1_000, 4, vec![0, 0, 0, 255])
                    .unwrap(),
            ],
        )
        .unwrap();
        let output = std::env::temp_dir().join(format!("sayflex-cancel-race-{request_id}"));
        std::fs::create_dir(&output).unwrap();
        let mut probe = ScreenReplayProbe {
            #[cfg(windows)]
            archive_source_edit: None,
            terminal_editor: false,
            #[cfg(windows)]
            spaced_paint: None,
            #[cfg(windows)]
            presented_result: None,
            #[cfg(windows)]
            last_result_state: None,
            capture,
            rect: bounds,
            restored_request_id: None,
            output: output.clone(),
            started: Instant::now(),
            index: 7,
            normal_repeat_only: false,
            partial_resume: None,
            export: None,
            failure_replay: None,
            presentation: None,
            request_id: Some(request_id),
            phase: ReplayPhase::CancelClosing(Instant::now()),
            completed: false,
            translation_dispatched: true,
            cancel_ack: false,
            failure_kind: None,
            loaded_model_id: None,
            cancelled_request_ids: Vec::new(),
            failure: None,
            lines: Vec::new(),
            final_result: None,
        };
        probe.begin_cancel(request_id);
        probe.observe_raw_screen_completion(request_id);
        assert!(matches!(probe.final_result, Some(Err(_))));
        assert!(!probe.cancel_ack);
        std::fs::remove_file(output.join("replay-receipt.txt")).unwrap();
        std::fs::remove_dir(output).unwrap();
    }
}
