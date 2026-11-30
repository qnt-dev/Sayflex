//! Observe the owned result window between individual worker replies.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use rust_protocol::TranslationWorkerEvent;
use slint::{ComponentHandle, Model};

use super::export::save_result_frame;
use crate::screen_result_window::ScreenResultWindowSlot;

#[derive(Default)]
pub(crate) struct SpacedPaintReplay {
    queued: Option<VecDeque<TranslationWorkerEvent>>,
    captured: i32,
    drawn: Option<Arc<AtomicBool>>,
    first: Option<Label>,
    last_capture: Option<Instant>,
}

#[derive(PartialEq)]
struct Label {
    caption: String,
    label: [f32; 4],
    source: [f32; 4],
    scroll: [f32; 2],
}

pub(crate) enum SpacedPaintAction {
    Wait,
    Deliver(TranslationWorkerEvent),
    Complete,
}

impl SpacedPaintReplay {
    pub(super) fn needs_events(&self) -> bool {
        self.queued.is_none()
    }

    pub(super) fn set_events(
        &mut self,
        events: Vec<TranslationWorkerEvent>,
        step: usize,
    ) -> Result<(), String> {
        let (last, partials) = events
            .split_last()
            .ok_or("empty spaced paint event queue")?;
        if partials.len() != (if step == 1 { 4 } else { 3 })
            || !partials
                .iter()
                .all(|event| matches!(event, TranslationWorkerEvent::ScreenBlockPartial { .. }))
            || !matches!(last, TranslationWorkerEvent::ScreenBlocksCompleted { .. })
        {
            return Err("five-line replay requires one genuine partial per completed row".into());
        }
        self.queued = Some(events.into());
        Ok(())
    }

    pub(super) fn poll(
        &mut self,
        slot: &ScreenResultWindowSlot,
        output: &Path,
        step: usize,
        completed: bool,
    ) -> Result<(SpacedPaintAction, Option<String>), String> {
        let pending = || Ok((SpacedPaintAction::Wait, None));
        let Some(events) = self.queued.as_mut() else {
            return pending();
        };
        let window = &slot.window;
        if !slot.is_presented() || !window.get_prepared() {
            return pending();
        }
        let terminal = events.is_empty();
        let finished_rows = if step == 1 { 5 } else { 4 };
        let expected_ready = if terminal {
            finished_rows
        } else {
            self.captured + 1
        };
        let expected_failed = i32::from(terminal && step == 2);
        let ready = window.get_screen_copy_ready_blocks();
        let translating = window.get_screen_translating();
        if ready < expected_ready || (terminal && (!completed || translating)) {
            return pending();
        }
        if ready != expected_ready
            || translating == terminal
            || window.get_screen_failed_blocks() != expected_failed
        {
            return Err(format!(
                "unexpected spaced state step={step} terminal={terminal} ready={ready} translating={translating}"
            ));
        }
        let footer = window.get_screen_notice_height();
        if footer != (if terminal && step == 1 { 0.0 } else { 52.0 })
            || window.get_screen_view_mode() != 3
            || window.window().scale_factor() != 1.0
            || [
                window.get_screen_image_content_width(),
                window.get_screen_image_content_height(),
            ] != [520.0, 222.0]
        {
            return Err(format!(
                "five-line replay requires fixed 96-DPI ON IMAGE layout and expected notice; footer={footer}"
            ));
        }
        let rows = window.get_screen_blocks();
        if rows.row_count() != 5
            || (expected_failed == 1
                && !rows.iter().last().is_some_and(|row| {
                    row.source.as_str() == "Color: white"
                        && row.failed
                        && row.failure_code.as_str() == "operation_deadline"
                }))
        {
            return Err("the five-line result or the controlled Color row is missing".into());
        }
        let first = rows
            .row_data(0)
            .ok_or("the first declared block is missing")?;
        if first.source.as_str() != "Interface: Type-C"
            || !first.translation.as_str().starts_with("Интерфейс")
            || !first.copy_ready
            || !first.placed
            || !first.replace_source
            || first.overflow
        {
            return Err(format!(
                "the first block has no visible, complete translated label: source={:?} text={:?}",
                first.source, first.translation
            ));
        }
        let anchor = Label {
            caption: first.translation.to_string(),
            label: [first.x, first.y, first.width, first.height],
            source: [
                first.source_x,
                first.source_y,
                first.source_width,
                first.source_height,
            ],
            scroll: [
                window.get_screen_scroll_x(),
                window.get_screen_scroll_offset(),
            ],
        };
        if self
            .first
            .as_ref()
            .is_some_and(|previous| previous != &anchor)
        {
            return Err(format!(
                "the first translated label changed from {:?} to {:?} at ready={ready}",
                self.first.as_ref().map(|label| label.label),
                anchor.label
            ));
        }

        let drawn = match self.drawn.as_ref() {
            Some(drawn) => drawn,
            None => {
                let drawn = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&drawn);
                slot.after_next_frame(move || flag.store(true, Ordering::Release))?;
                self.drawn = Some(drawn);
                return pending();
            }
        };
        if !drawn.load(Ordering::Acquire) {
            return pending();
        }
        let sample = if terminal {
            "terminal".to_owned()
        } else {
            ready.to_string()
        };
        let filename = format!("step-{step}-paint-{sample}.png");
        let file = output.join(&filename);
        if !save_result_frame(slot, &file, true)? {
            self.drawn = None;
            return pending();
        }
        let bounds = rust_platform_windows::visible_overlay_bounds(slot.handle())?
            .ok_or("the measured result window is hidden")?;
        let elapsed = self
            .last_capture
            .map(|previous| previous.elapsed().as_millis());
        if elapsed.is_some_and(|value| value <= 100) {
            return Err("spaced captures did not exceed the refresh coalescing interval".into());
        }
        let row = serde_json::json!({
            "step": step, "sample": sample, "ready": ready, "failed": expected_failed,
            "footer": footer, "hwnd": slot.handle(), "bounds": bounds, "label": anchor.label,
            "source": anchor.source, "scroll": anchor.scroll, "caption": anchor.caption,
            "filename": filename, "since_capture_ms": elapsed,
        });
        self.first.get_or_insert(anchor);
        self.drawn = None;
        self.last_capture = Some(Instant::now());
        if let Some(next) = events.pop_front() {
            self.captured += 1;
            Ok((
                SpacedPaintAction::Deliver(next),
                Some(format!("spaced_paint {row}")),
            ))
        } else {
            Ok((
                SpacedPaintAction::Complete,
                Some(format!("spaced_paint {row}")),
            ))
        }
    }
}
