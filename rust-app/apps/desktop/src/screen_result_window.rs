//! Dedicated ownership and native lifetime for translated screenshots.
//!
//! A screen result is intentionally never a mode of `TranslationPreview`.
//! Each request keeps one Slint component and one HWND from first reveal until
//! retirement. Pinning changes only z-order; dragging and resizing retain the
//! same window and renderer.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use rust_protocol::{PhysicalRect, RequestId};
use slint::{
    ComponentHandle, Model, PhysicalPosition, PhysicalSize,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};

use crate::{
    RuntimeEvent, ScreenEditorAction, ScreenTranslationWindow, dispatch_runtime_event,
    native_window_handle,
    overlay_presenter::{
        CaptureExcludedOverlay, OverlayContract, OverlayPresenter, PresentationTicket,
    },
    screen_result::{ScreenCopyMode, ScreenCopySnapshot, ScreenResultSnapshot},
    screen_result_view, slint_window_handle,
};

#[derive(Clone)]
pub(crate) struct ScreenCopyOwner {
    request_id: RequestId,
    retired: Arc<AtomicBool>,
}

impl ScreenCopyOwner {
    pub(crate) fn current_slot(
        &self,
        registry: &ScreenResultWindowRegistry,
    ) -> Option<ScreenResultWindowSlot> {
        if self.retired.load(Ordering::Acquire) {
            return None;
        }
        registry
            .slot_for_request(self.request_id)
            .filter(|slot| Arc::ptr_eq(&slot.retired, &self.retired))
    }
}

#[derive(Default)]
struct ScreenCopyPresentation {
    displayed: ScreenCopySnapshot,
    confirmed: Option<(ScreenCopyMode, String)>,
}

impl ScreenCopyPresentation {
    fn contents(&self, window: &ScreenTranslationWindow, mode: ScreenCopyMode) -> Option<String> {
        let selected = usize::try_from(window.get_screen_selected_block()).ok();
        let not_translated = window.get_screen_untranslated_label();
        self.displayed
            .contents(mode, selected, not_translated.as_str())
    }

    fn matches(&self, window: &ScreenTranslationWindow, mode: ScreenCopyMode, text: &str) -> bool {
        self.contents(window, mode).as_deref() == Some(text)
    }

    fn clear_stale_confirmation(&mut self, window: &ScreenTranslationWindow) {
        if self
            .confirmed
            .as_ref()
            .is_some_and(|(mode, text)| !self.matches(window, *mode, text))
        {
            self.confirmed = None;
            window.set_screen_copied(false);
        }
    }
}

#[derive(Clone)]
pub(crate) struct ScreenResultReplacementView {
    mode: i32,
    selected: Option<String>,
    scroll: (f32, f32),
    pinned: bool,
    pose: Option<(PhysicalPosition, PhysicalSize)>,
    content_size: (f32, f32),
    preserved_min_height: f32,
}

#[derive(Clone)]
pub(crate) struct ScreenResultWindowSlot {
    pub(crate) window: Rc<ScreenTranslationWindow>,
    displayed_copy: Rc<RefCell<ScreenCopyPresentation>>,
    presenter: Option<OverlayPresenter>,
    request_id: RequestId,
    native_handle: Rc<Cell<u64>>,
    attached: Rc<Cell<bool>>,
    shown: Rc<Cell<bool>>,
    pinned: Rc<Cell<bool>>,
    retired: Arc<AtomicBool>,
    capture_id: Rc<Cell<RequestId>>,
    inherited_pose: Rc<Cell<Option<(PhysicalPosition, PhysicalSize)>>>,
    inherited_scroll: Rc<Cell<Option<(f32, f32)>>>,
    retire_count: Rc<Cell<u32>>,
    presentation_anchor: Arc<Mutex<Option<PhysicalRect>>>,
    attachment_failure: Rc<Cell<Option<u64>>>,
}

impl ScreenResultWindowSlot {
    pub(crate) fn apply_snapshot(&self, snapshot: &ScreenResultSnapshot) -> Result<(), String> {
        let layout = screen_result_view::apply_snapshot(
            &self.window,
            snapshot,
            self.result_layout_region(),
        )?;
        self.capture_id.set(snapshot.capture_id);
        // Accepted partials can advance before the queued refresh updates the copy menu.
        {
            let mut copy = self.displayed_copy.borrow_mut();
            copy.displayed = snapshot.copy_snapshot();
            copy.clear_stale_confirmation(&self.window);
        }
        if !self.window.get_screen_translating() {
            let overflow = layout
                .iter()
                .enumerate()
                .filter(|(_, block)| block.overflow)
                .map(|(index, block)| {
                    let reason = if block.not_placeable {
                        "source_kept"
                    } else {
                        "clipped_preview"
                    };
                    (index + 1, block.block_id.diagnostic_id(), reason)
                })
                .collect::<Vec<_>>();
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={} stage=layout mode={} blocks={} overflow={overflow:?}",
                snapshot.request_id,
                self.window.get_screen_view_mode(),
                layout.len(),
            ));
        }
        Ok(())
    }

    fn result_layout_region(&self) -> Option<PhysicalRect> {
        if self.is_presented() {
            return self
                .window
                .window()
                .with_winit_window(|native| {
                    native.current_monitor().map(|monitor| {
                        let position = monitor.position();
                        let size = monitor.size();
                        PhysicalRect {
                            x: position.x,
                            y: position.y,
                            width: size.width,
                            height: size.height,
                        }
                    })
                })
                .flatten();
        }
        // A fresh result fits the capture monitor. A replacement keeps the pose
        // of the previous result, which may have moved before the retry.
        self.inherited_pose
            .get()
            .map(|(position, size)| PhysicalRect {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
            })
    }

    pub(crate) fn replacement_view(&self) -> ScreenResultReplacementView {
        let window = &self.window;
        let selected = usize::try_from(window.get_screen_selected_block())
            .ok()
            .and_then(|index| window.get_screen_blocks().row_data(index))
            .map(|row| row.block_id.to_string());
        let pose = if self.is_presented() {
            #[cfg(windows)]
            let native = rust_platform_windows::owned_overlay_bounds(self.handle())
                .ok()
                .flatten()
                .and_then(|[x, y, right, bottom]| {
                    let width = u32::try_from(right.checked_sub(x)?).ok()?;
                    let height = u32::try_from(bottom.checked_sub(y)?).ok()?;
                    (width > 0 && height > 0).then_some((
                        PhysicalPosition::new(x, y),
                        PhysicalSize::new(width, height),
                    ))
                });
            #[cfg(not(windows))]
            let native = Some((window.window().position(), window.window().size()));
            native
        } else {
            self.inherited_pose.get()
        };
        ScreenResultReplacementView {
            mode: window.get_screen_view_mode(),
            selected,
            scroll: self.inherited_scroll.get().unwrap_or_else(|| {
                (
                    window.get_screen_scroll_x(),
                    window.get_screen_scroll_offset(),
                )
            }),
            pinned: self.is_pinned(),
            pose,
            content_size: (
                window.get_screen_content_width(),
                window.get_screen_content_height(),
            ),
            preserved_min_height: window.get_screen_preserved_min_height(),
        }
    }

    pub(crate) fn inherit_view(&self, state: &ScreenResultReplacementView) {
        self.window.set_screen_view_mode(state.mode);
        self.pinned.set(state.pinned);
        self.window.set_pinned(state.pinned);
        self.window.set_screen_content_width(state.content_size.0);
        self.window.set_screen_content_height(state.content_size.1);
        self.window
            .set_screen_preserved_min_height(state.preserved_min_height);
        self.inherited_pose.set(state.pose);
        self.inherited_scroll.set(Some(state.scroll));
    }

    pub(crate) fn restore_selection_and_scroll(
        &self,
        state: &ScreenResultReplacementView,
        preferred: Option<&str>,
    ) {
        let rows = self.window.get_screen_blocks();
        let selected = preferred
            .or(state.selected.as_deref())
            .and_then(|id| rows.iter().position(|row| row.block_id.as_str() == id));
        self.set_selected_block(selected.map_or(-1, |i| i as i32));
        self.window
            .invoke_screen_restore_scroll(state.scroll.0, state.scroll.1);
    }

    pub(crate) fn set_selected_block(&self, index: i32) {
        self.window.set_screen_selected_block(index);
        self.displayed_copy
            .borrow_mut()
            .clear_stale_confirmation(&self.window);
    }

    pub(crate) fn is_presented(&self) -> bool {
        self.presenter
            .as_ref()
            .is_some_and(|presenter| presenter.is_presented_at(self.handle()))
    }

    #[cfg(all(windows, feature = "inspect"))]
    pub(crate) fn after_next_frame(
        &self,
        callback: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        self.presenter
            .as_ref()
            .ok_or("result window has no frame presenter")?
            .after_next_frame(self.window.window(), callback)
    }

    pub(crate) fn wire_copy_action(&self, dispatch: impl Fn(RuntimeEvent) + 'static) {
        let window = self.window.as_weak();
        let displayed = Rc::clone(&self.displayed_copy);
        let update_confirmation = move || {
            if let Some(window) = window.upgrade() {
                displayed.borrow_mut().clear_stale_confirmation(&window);
            }
        };
        let update_selection = update_confirmation.clone();
        self.window
            .on_screen_block_selected(move |_| update_selection());
        self.window
            .on_screen_untranslated_label_changed(update_confirmation);

        let window = self.window.as_weak();
        let displayed = Rc::clone(&self.displayed_copy);
        let owner = ScreenCopyOwner {
            request_id: self.request_id,
            retired: Arc::clone(&self.retired),
        };
        self.window.on_screen_copy_text_requested(move |choice| {
            let (Some(window), Some(mode)) =
                (window.upgrade(), ScreenCopyMode::from_ui(choice.as_str()))
            else {
                return;
            };
            // Freeze the payload at the click. A refresh may precede delivery of the UI event.
            let text = displayed.borrow().contents(&window, mode);
            if let Some(text) = text {
                dispatch(RuntimeEvent::ScreenCopyTextRequested {
                    owner: owner.clone(),
                    mode,
                    text,
                });
            } else {
                window.set_screen_copy_failed(true);
            }
        });
    }

    pub(crate) fn clear_copy_confirmation(&self) {
        self.displayed_copy.borrow_mut().confirmed = None;
        self.window.set_screen_copied(false);
    }

    pub(crate) fn confirm_copy(&self, mode: ScreenCopyMode, text: String) {
        let mut copy = self.displayed_copy.borrow_mut();
        // The clipboard contains the text sent at the click, which may differ from this revision.
        let matches = copy.matches(&self.window, mode, &text);
        copy.confirmed = matches.then_some((mode, text));
        self.window.set_screen_copied(matches);
    }

    pub(crate) fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub(crate) fn handle(&self) -> u64 {
        let remembered = self.native_handle.get();
        if remembered != 0 {
            remembered
        } else {
            slint_window_handle(self.window.window()).unwrap_or(0)
        }
    }

    pub(crate) fn is_pinned(&self) -> bool {
        self.pinned.get()
    }

    pub(crate) fn is_current_presentation(&self, ticket: PresentationTicket) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self
                .presenter
                .as_ref()
                .is_some_and(|presenter| presenter.is_current_presentation(ticket))
    }

    pub(crate) fn is_current_presentation_failure(&self, ticket: PresentationTicket) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self
                .presenter
                .as_ref()
                .is_some_and(|presenter| presenter.is_current_failure(ticket))
    }

    fn record_attachment_failure(&self) -> u64 {
        static NEXT_FAILURE: AtomicU64 = AtomicU64::new(1);
        let attempt = NEXT_FAILURE.fetch_add(1, Ordering::Relaxed);
        self.attachment_failure.set(Some(attempt));
        attempt
    }

    pub(crate) fn is_current_attachment_failure(&self, attempt: u64) -> bool {
        !self.retired.load(Ordering::Acquire) && self.attachment_failure.get() == Some(attempt)
    }

    #[cfg(test)]
    fn component_id(&self) -> usize {
        Rc::as_ptr(&self.window) as usize
    }

    #[cfg(test)]
    pub(crate) fn test_slot(request_id: RequestId, handle: u64) -> Self {
        Self {
            window: Rc::new(ScreenTranslationWindow::new().expect("test screen window")),
            displayed_copy: Default::default(),
            presenter: None,
            request_id,
            native_handle: Rc::new(Cell::new(handle)),
            attached: Rc::new(Cell::new(true)),
            shown: Rc::new(Cell::new(true)),
            pinned: Rc::new(Cell::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
            capture_id: Rc::new(Cell::new(request_id)),
            inherited_pose: Default::default(),
            inherited_scroll: Default::default(),
            retire_count: Rc::new(Cell::new(0)),
            presentation_anchor: Arc::new(Mutex::new(None)),
            attachment_failure: Rc::new(Cell::new(None)),
        }
    }

    #[cfg(test)]
    fn set_test_pinned(&self, pinned: bool) {
        self.pinned.set(pinned);
    }

    #[cfg(test)]
    fn test_retire_count(&self) -> u32 {
        self.retire_count.get()
    }
}

#[derive(Default)]
pub(crate) struct ScreenResultWindowRegistry {
    slots: HashMap<RequestId, ScreenResultWindowSlot>,
    // Only physically displayed. Queued UI actions and clipboard/worker replies
    // resolve through slots, so an old handle can never address its successor.
    predecessors: HashMap<RequestId, ScreenResultWindowSlot>,
}

impl ScreenResultWindowRegistry {
    pub(crate) fn start_handoff(
        &mut self,
        old: &ScreenResultWindowSlot,
        next: &ScreenResultWindowSlot,
        old_presented: bool,
    ) {
        self.slots.remove(&old.request_id());
        let waiting = self.predecessors.remove(&old.request_id());
        let visible = if old_presented {
            if let Some(waiting) = waiting {
                retire_screen_result(&waiting, "replacement_presented");
            }
            // Drag and resize operate directly on the native handle.
            old.window.on_begin_drag(|| {});
            old.window.on_begin_resize(|| {});
            Some(old.clone())
        } else {
            retire_screen_result(old, "replacement_superseded");
            waiting
        };
        if let Some(visible) = visible {
            self.predecessors.insert(next.request_id(), visible);
        }
        self.insert(next.clone());
    }

    pub(crate) fn finish_handoff(&mut self, request_id: RequestId, reason: &str) {
        if let Some(slot) = self.slots.get(&request_id) {
            slot.inherited_pose.take();
            slot.inherited_scroll.take();
        }
        if let Some(old) = self.predecessors.remove(&request_id) {
            retire_screen_result(&old, reason);
        }
    }

    pub(crate) fn expire_predecessor_pixels(&mut self, capture_id: RequestId) {
        self.predecessors.retain(|_, old| {
            let keep = old.capture_id.get() != capture_id;
            if !keep {
                retire_screen_result(old, "pixels_expired");
            }
            keep
        });
    }

    pub(crate) fn insert(
        &mut self,
        slot: ScreenResultWindowSlot,
    ) -> Option<ScreenResultWindowSlot> {
        self.slots.insert(slot.request_id(), slot)
    }

    pub(crate) fn slot_for_request(&self, request_id: RequestId) -> Option<ScreenResultWindowSlot> {
        self.slots.get(&request_id).cloned()
    }

    pub(crate) fn slot_by_handle(&self, window_handle: u64) -> Option<ScreenResultWindowSlot> {
        (window_handle != 0)
            .then(|| {
                self.slots
                    .values()
                    .find(|slot| slot.handle() == window_handle)
                    .cloned()
            })
            .flatten()
    }

    pub(crate) fn retire(
        &mut self,
        request_id: RequestId,
        reason: &str,
    ) -> Option<ScreenResultWindowSlot> {
        self.finish_handoff(request_id, reason);
        let slot = self.slots.remove(&request_id)?;
        retire_screen_result(&slot, reason);
        Some(slot)
    }

    pub(crate) fn retire_all(&mut self, reason: &str) {
        for (_, slot) in self.predecessors.drain() {
            retire_screen_result(&slot, reason);
        }
        for (_, slot) in self.slots.drain() {
            retire_screen_result(&slot, reason);
        }
    }

    pub(crate) fn retire_unpinned_except(
        &mut self,
        keep_request: Option<RequestId>,
        reason: &str,
    ) -> Vec<RequestId> {
        let requests = self
            .slots
            .iter()
            .filter_map(|(&request_id, slot)| {
                (!slot.is_pinned()
                    && !slot.window.get_screen_saving_file()
                    && Some(request_id) != keep_request)
                    .then_some(request_id)
            })
            .collect::<Vec<_>>();
        for request_id in &requests {
            self.retire(*request_id, reason);
        }
        requests
    }

    pub(crate) fn cloak_presented_for_capture(
        &self,
    ) -> Result<Vec<CaptureExcludedOverlay>, String> {
        cloak_screen_results_for_capture(self)
    }
}

pub(crate) fn get_or_create_screen_result_slot(
    registry: &RefCell<ScreenResultWindowRegistry>,
    request_id: RequestId,
    create: impl FnOnce() -> Result<ScreenResultWindowSlot, String>,
) -> Result<ScreenResultWindowSlot, String> {
    let existing = registry.borrow().slot_for_request(request_id);
    match existing {
        Some(slot) => Ok(slot),
        None => {
            let slot = create()?;
            registry.borrow_mut().insert(slot.clone());
            Ok(slot)
        }
    }
}

pub(crate) fn retire_screen_result_slot_by_handle(
    registry: &RefCell<ScreenResultWindowRegistry>,
    window_handle: u64,
    before_retire: impl FnOnce(),
) -> Option<RequestId> {
    let slot = registry.borrow().slot_by_handle(window_handle)?;
    let request_id = slot.request_id();
    before_retire();
    registry.borrow_mut().retire(request_id, "close");
    Some(request_id)
}

pub(crate) fn create_screen_result_window(
    request_id: RequestId,
    previous_compact: Option<RequestId>,
) -> Result<ScreenResultWindowSlot, String> {
    let window = Rc::new(
        ScreenTranslationWindow::new()
            .map_err(|error| format!("could not create screen-result window: {error}"))?,
    );
    window.set_request_id(request_id.to_string().into());
    let weak = window.as_weak();
    let presenter = OverlayPresenter::install_content_gated(
        window.window(),
        "screen_result_window",
        OverlayContract::Interactive,
        Some(Arc::new(move |presentation| {
            if let Some(window) = weak.upgrade() {
                window.set_prepared(true);
                dispatch_runtime_event(RuntimeEvent::ScreenResultPresented {
                    request_id,
                    presentation,
                    previous_compact,
                });
            }
        })),
    )?;
    let presentation_anchor = Arc::new(Mutex::new(None));
    let failure_anchor = Arc::clone(&presentation_anchor);
    presenter.set_failure_callback(move |ticket, error| {
        let anchor = *failure_anchor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(anchor) = anchor {
            dispatch_runtime_event(RuntimeEvent::ScreenResultPresentationFailed {
                request_id,
                anchor,
                error: error.to_owned(),
                presentation: Some(ticket),
                attachment_attempt: None,
            });
        }
    });
    wire_screen_result_window(&window);
    let slot = ScreenResultWindowSlot {
        window,
        displayed_copy: Default::default(),
        presenter: Some(presenter),
        request_id,
        native_handle: Rc::new(Cell::new(0)),
        attached: Rc::new(Cell::new(false)),
        shown: Rc::new(Cell::new(false)),
        pinned: Rc::new(Cell::new(false)),
        retired: Arc::new(AtomicBool::new(false)),
        capture_id: Rc::new(Cell::new(request_id)),
        inherited_pose: Default::default(),
        inherited_scroll: Default::default(),
        retire_count: Rc::new(Cell::new(0)),
        presentation_anchor,
        attachment_failure: Rc::new(Cell::new(None)),
    };
    slot.wire_copy_action(dispatch_runtime_event);
    Ok(slot)
}

pub(crate) fn present_screen_result(
    slot: &ScreenResultWindowSlot,
    anchor: PhysicalRect,
) -> Result<(), String> {
    if slot.retired.load(Ordering::Acquire) {
        return Err("screen-result window is already retired".to_owned());
    }
    // A queued attachment error belongs only to the attempt that produced it.
    // Starting another presentation invalidates it even before the next frame.
    slot.attachment_failure.set(None);
    *slot
        .presentation_anchor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(anchor);
    if slot.attached.get()
        && let Some(presenter) = slot.presenter.as_ref()
        && presenter.is_presented_at(slot.handle())
    {
        // The user may have moved or resized this HWND since its first frame.
        presenter.content_changed(slot.window.window(), true);
        slot.window.window().request_redraw();
        return Ok(());
    }
    if let Some((_, size)) = slot.inherited_pose.get() {
        slot.window.window().set_size(size);
    } else {
        slot.window.window().set_size(slint::LogicalSize::new(
            slot.window.get_screen_content_width(),
            slot.window.get_screen_content_height() + 38.0 + slot.window.get_screen_notice_height(),
        ));
    }
    if slot.attached.get() {
        return present_attached(slot, anchor);
    }
    if slot.shown.replace(true) {
        return Ok(());
    }

    slot.window.set_prepared(false);
    slot.window
        .window()
        .set_position(PhysicalPosition::new(-32_000, -32_000));
    slot.window
        .show()
        .map_err(|error| format!("could not create screen-result surface: {error}"))?;

    let pending = slot.clone();
    let weak = slot.window.as_weak();
    slint::spawn_local(async move {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if pending.retired.load(Ordering::Acquire) {
            let _ = window.hide();
            return;
        }
        let result = window
            .window()
            .winit_window()
            .await
            .ok()
            .as_deref()
            .and_then(native_window_handle)
            .ok_or_else(|| "native screen-result HWND is unavailable".to_owned())
            .and_then(|handle| {
                if pending.retired.load(Ordering::Acquire) {
                    let _ = window.hide();
                    return Ok(());
                }
                pending.native_handle.set(handle);
                rust_platform_windows::configure_screen_result_window(
                    handle,
                    pending.pinned.get(),
                )?;
                rust_platform_windows::conceal_overlay_window(handle)?;
                pending
                    .presenter
                    .as_ref()
                    .ok_or_else(|| "screen-result presenter is unavailable".to_owned())?
                    .attach(handle)?;
                pending.attached.set(true);
                pending.attachment_failure.set(None);
                present_attached(&pending, anchor)
            });
        if let Err(error) = result {
            pending.shown.set(false);
            dispatch_runtime_event(attachment_failure_event(&pending, anchor, error));
        }
    })
    .map_err(|error| format!("could not schedule screen-result attachment: {error}"))?;
    Ok(())
}

fn attachment_failure_event(
    slot: &ScreenResultWindowSlot,
    anchor: PhysicalRect,
    error: String,
) -> RuntimeEvent {
    // abort_prepare already reports its ticket. Keep that identity when the
    // enclosing attachment future also receives the error, so this duplicate
    // cannot later retire a newer presentation of the same request.
    let presentation = slot
        .presenter
        .as_ref()
        .and_then(OverlayPresenter::current_failure_ticket);
    RuntimeEvent::ScreenResultPresentationFailed {
        request_id: slot.request_id,
        anchor,
        error,
        presentation,
        attachment_attempt: presentation
            .is_none()
            .then(|| slot.record_attachment_failure()),
    }
}

fn present_attached(slot: &ScreenResultWindowSlot, anchor: PhysicalRect) -> Result<(), String> {
    let presenter = slot
        .presenter
        .as_ref()
        .ok_or_else(|| "screen-result presenter is unavailable".to_owned())?;
    let handle = slot.handle();
    if handle == 0 {
        return Err("native screen-result HWND is unavailable".to_owned());
    }
    rust_platform_windows::configure_screen_result_window(handle, slot.pinned.get())?;
    let right = i64::from(anchor.x)
        .saturating_add(i64::from(anchor.width))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let bottom = i64::from(anchor.y)
        .saturating_add(i64::from(anchor.height))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    presenter.content_changed(slot.window.window(), true);
    // A completion or view change can land before the previous update's first
    // frame. content_changed has already invalidated its queued reveal; keep
    // that ticket and its watchdog instead of trying to prepare a second one.
    let pending = presenter.pending_ticket();
    let ticket = match pending {
        Some(ticket) => ticket,
        None => presenter.begin_prepare()?,
    };
    // begin_prepare parks the HWND while waiting for its first rendered frame.
    // Placement must happen after that parking step, or reveal succeeds while
    // the result is still at the off-screen prewarm coordinate.
    let position = match slot.inherited_pose.get() {
        Some((position, size)) => restore_native_pose(slot, position, size),
        None => rust_platform_windows::position_screen_result_window_for_region(
            handle,
            (anchor.x, anchor.y, right, bottom),
        ),
    };
    if let Err(error) = position {
        presenter.abort_prepare(slot.window.window(), ticket, "position", &error);
        return Err(error);
    }
    if let Some((x, y)) = slot.inherited_scroll.get() {
        slot.window.invoke_screen_restore_scroll(x, y);
    }
    if pending.is_none()
        && let Err(error) = presenter.await_frame(slot.window.window(), ticket)
    {
        presenter.abort_prepare(slot.window.window(), ticket, "await_frame", &error);
        return Err(error);
    }
    Ok(())
}

fn restore_native_pose(
    slot: &ScreenResultWindowSlot,
    position: PhysicalPosition,
    size: PhysicalSize,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Restore the outer physical rectangle after begin_prepare parks the HWND.
        // Applying the position first via winit can resize it again on a DPI change.
        rust_platform_windows::restore_screen_result_window_bounds(
            slot.handle(),
            (position.x, position.y),
            (size.width, size.height),
        )
    }
    #[cfg(not(windows))]
    {
        slot.window.window().set_position(position);
        slot.window.window().set_size(size);
        Ok(())
    }
}

pub(crate) fn pin_screen_result(slot: &ScreenResultWindowSlot, pinned: bool) -> Result<(), String> {
    let handle = slot.handle();
    if handle == 0 {
        // A retry can inherit pinning before Slint has created its HWND.
        slot.pinned.set(pinned);
        slot.window.set_pinned(pinned);
        return Ok(());
    }
    rust_platform_windows::set_screen_result_window_pinned(handle, pinned)?;
    slot.pinned.set(pinned);
    slot.window.set_pinned(pinned);
    Ok(())
}

pub(crate) fn retire_screen_result(slot: &ScreenResultWindowSlot, reason: &str) {
    if slot.retired.swap(true, Ordering::AcqRel) {
        return;
    }
    slot.displayed_copy
        .replace(ScreenCopyPresentation::default());
    slot.retire_count
        .set(slot.retire_count.get().saturating_add(1));
    slot.window.set_screen_editor_visible(false);
    slot.window.set_screen_crop_image(slint::Image::default());
    slot.window.set_screen_capture_reported_protection(false);
    slot.window.set_screen_use_repaired_image(false);
    slot.window
        .set_screen_repaired_image(slint::Image::default());
    slot.window.set_prepared(false);
    if let Some(presenter) = &slot.presenter {
        presenter.retire(slot.window.window(), reason);
    } else {
        let _ = slot.window.hide();
    }
    let handle = slot.handle();
    if handle != 0 {
        rust_platform_windows::clear_screen_result_window_mode(handle);
    }
}

pub(crate) fn cloak_screen_results_for_capture(
    registry: &ScreenResultWindowRegistry,
) -> Result<Vec<CaptureExcludedOverlay>, String> {
    let mut excluded = Vec::new();
    for slot in registry
        .slots
        .values()
        .chain(registry.predecessors.values())
    {
        let Some(presenter) = &slot.presenter else {
            continue;
        };
        match presenter.cloak_for_capture() {
            Ok(Some(surface)) => excluded.push(surface),
            Ok(None) => {}
            Err(error) => {
                for surface in &excluded {
                    let _ = surface.restore();
                }
                return Err(error);
            }
        }
    }
    Ok(excluded)
}

fn dispatch_screen_editor_action(
    window: &slint::Weak<ScreenTranslationWindow>,
    action: ScreenEditorAction,
) {
    if let Some(window) = window.upgrade()
        && let Some(session_id) = RequestId::parse(window.get_screen_editor_session_id().as_str())
    {
        dispatch_runtime_event(RuntimeEvent::ScreenEditorAction { session_id, action });
    }
}

fn wire_screen_result_window(window: &ScreenTranslationWindow) {
    {
        let weak = window.as_weak();
        window.on_screen_close_requested(move || {
            if let Some(window) = weak.upgrade()
                && let Some(handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::DismissTranslationPreview(handle));
            }
        });
    }
    let weak = window.as_weak();
    window.on_screen_editor_save_requested(move || {
        dispatch_screen_editor_action(&weak, ScreenEditorAction::Commit);
    });
    let weak = window.as_weak();
    window.on_screen_editor_confirm_requested(move || {
        dispatch_screen_editor_action(&weak, ScreenEditorAction::Confirm);
    });
    window.on_screen_editor_valid_split(|text| {
        crate::screen_result::parse_ocr_split(text.as_str()).is_some()
    });
    let weak = window.as_weak();
    window.on_screen_editor_split_requested(move |cut| {
        if let (Ok(cut_fragment), Some(window)) = (usize::try_from(cut), weak.upgrade()) {
            dispatch_screen_editor_action(
                &weak,
                ScreenEditorAction::Split {
                    cut_fragment,
                    confirmed_source: window.get_screen_editor_original().to_string(),
                },
            );
        }
    });
    let weak = window.as_weak();
    window.on_screen_editor_merge_requested(move || {
        dispatch_screen_editor_action(&weak, ScreenEditorAction::Merge);
    });
    let weak = window.as_weak();
    window.on_screen_editor_cancel_requested(move || {
        dispatch_screen_editor_action(&weak, ScreenEditorAction::Cancel);
    });
    let weak = window.as_weak();
    window.on_screen_editor_retry_requested(move || {
        dispatch_screen_editor_action(&weak, ScreenEditorAction::Retry);
    });
    {
        let weak = window.as_weak();
        window.on_screen_translation_retry_requested(move || {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::ScreenTranslationRetryRequested {
                    window_handle,
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_screen_target_language_requested(move |code| {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::ScreenTargetLanguageRequested {
                    window_handle,
                    code: code.to_string(),
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_screen_view_state_changed(move |mode| {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::ScreenViewModeChanged {
                    window_handle,
                    mode,
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.window().on_winit_window_event(move |_, event| {
            if matches!(event, WindowEvent::ScaleFactorChanged { .. })
                && let Some(window) = weak.upgrade()
                && window.get_prepared()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                // Reflow after Slint has processed the DPI event. The normal
                // view refresh leaves the user's native window pose in place.
                dispatch_runtime_event(RuntimeEvent::ScreenResultDpiChanged { window_handle });
            }
            EventResult::Propagate
        });
    }
    {
        let weak = window.as_weak();
        window.on_screen_block_edit_requested(move |block_index| {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::ScreenBlockEditRequested {
                    window_handle,
                    block_index,
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_screen_save_file_requested(move |kind| {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
                && let Some(kind) =
                    crate::screen_image_export::ScreenImageExportKind::from_ui(&kind)
            {
                dispatch_runtime_event(RuntimeEvent::ScreenSaveFileRequested {
                    window_handle,
                    kind,
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_screen_delete_image_requested(move || {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::ScreenDeleteImageRequested { window_handle });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_pin_state_changed(move |pinned| {
            if let Some(window) = weak.upgrade()
                && let Some(window_handle) = slint_window_handle(window.window())
            {
                dispatch_runtime_event(RuntimeEvent::TranslationPreviewPinChanged {
                    window_handle,
                    pinned,
                });
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_begin_drag(move || {
            if let Some(window) = weak.upgrade()
                && let Some(handle) = slint_window_handle(window.window())
                && let Err(error) = rust_platform_windows::begin_borderless_window_drag(handle)
            {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_result drag=failed hwnd={handle} error={error}"
                ));
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_begin_resize(move || {
            if let Some(window) = weak.upgrade()
                && let Err(error) =
                    crate::translation_view::begin_slint_window_resize(window.window(), 7)
            {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_result resize=failed edge=southeast error={error}"
                ));
            }
        });
    }
}

#[cfg(all(test, windows))]
mod native_dpi_tests;

#[cfg(test)]
mod screen_result_window_tests {
    use std::cell::{Cell, RefCell};

    use rust_protocol::{PhysicalRect, RequestId};

    use crate::screen_result::{ScreenCopyMode, ScreenResultSnapshot};

    use super::{
        ScreenResultWindowRegistry, ScreenResultWindowSlot, get_or_create_screen_result_slot,
        retire_screen_result_slot_by_handle,
    };

    #[test]
    fn first_result_and_restored_result_can_create_after_registry_lookup() {
        i_slint_backend_testing::init_no_event_loop();
        let registry = RefCell::new(ScreenResultWindowRegistry::default());
        let first_request = RequestId::new();
        let first = ScreenResultWindowSlot::test_slot(first_request, 41);
        let slot = get_or_create_screen_result_slot(&registry, first_request, || Ok(first.clone()))
            .expect("first completed result opens");
        assert_eq!(slot.handle(), 41);

        let reused = get_or_create_screen_result_slot(&registry, first_request, || {
            panic!("an existing result must reuse its window")
        })
        .expect("existing result reuses its window");
        assert_eq!(reused.component_id(), slot.component_id());

        assert_eq!(
            registry
                .borrow_mut()
                .retire(first_request, "test")
                .unwrap()
                .handle(),
            41
        );
        let restored = ScreenResultWindowSlot::test_slot(first_request, 43);
        let slot = get_or_create_screen_result_slot(&registry, first_request, || Ok(restored))
            .expect("restored result opens after the earlier window closed");
        assert_eq!(slot.handle(), 43);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn protected_capture_notice_stays_with_its_result_and_yields_to_errors() {
        use i_slint_backend_testing::ElementHandle;
        use slint::{ComponentHandle, LogicalSize};

        i_slint_backend_testing::init_no_event_loop();
        let pinned = ScreenResultWindowSlot::test_slot(RequestId::new(), 0);
        super::pin_screen_result(&pinned, true).unwrap();
        let current = ScreenResultWindowSlot::test_slot(RequestId::new(), 0);
        for slot in [&pinned, &current] {
            slot.window.show().unwrap();
            slot.window
                .window()
                .set_size(LogicalSize::new(420.0, 320.0));
        }
        pinned.window.set_screen_capture_reported_protection(true);
        let visible = |slot: &ScreenResultWindowSlot, text| {
            ElementHandle::find_by_accessible_label(&*slot.window, text)
                .next()
                .is_some()
        };
        let warning = "Windows may have hidden protected content in the capture.";
        assert!(visible(&pinned, warning));
        assert!(!visible(&current, warning));
        assert!(!visible(&pinned, "Retry translation"));

        pinned
            .window
            .set_screen_translation_notice("Translation failed".into());
        assert!(visible(&pinned, "Translation failed"));
        assert!(visible(&pinned, "Retry translation"));
        assert!(!visible(&pinned, warning));

        pinned.window.set_screen_translation_notice("".into());
        pinned.window.set_screen_translating(true);
        assert!(visible(&pinned, "Translating…"));
        assert!(!visible(&pinned, warning));
        pinned.window.set_screen_translating(false);
        assert!(visible(&pinned, warning));

        super::retire_screen_result(&pinned, "test");
        assert!(!pinned.window.get_screen_capture_reported_protection());
        assert!(!current.window.get_screen_capture_reported_protection());
    }

    #[test]
    fn selected_caption_copy_uses_the_whole_document_phrase() {
        use crate::ScreenBlockOverlay;
        use slint::{ModelRc, VecModel};

        i_slint_backend_testing::init_no_event_loop();
        let slot = ScreenResultWindowSlot::test_slot(RequestId::new(), 48);
        slot.window
            .set_screen_blocks(ModelRc::new(VecModel::from(vec![ScreenBlockOverlay {
                source: "RGB light".into(),
                translation: "RGB-подсветка".into(),
                dual_pair: true,
                ..Default::default()
            }])));
        slot.window.set_screen_selected_block(0);
        let caption = crate::screen_result::ScreenResultBlockSnapshot {
            block_id: rust_protocol::ScreenBlockId::from("rgb-caption"),
            source: "RGB light".into(),
            translation: "RGB-подсветка".into(),
            completion: rust_protocol::BlockCompletion::Completed,
            failure_message: None,
            bounds: PhysicalRect {
                x: 16,
                y: 8,
                width: 70,
                height: 48,
            },
            fragments: vec![],
            quad: None,
            fragment_quads: vec![],
            confidence_milli: 950,
            ocr_readings_disagree: false,
        };
        let snapshot = ScreenResultSnapshot {
            request_id: RequestId::new(),
            capture_id: RequestId::new(),
            revision: 1,
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            crop: None,
            crop_rect: caption.bounds,
            blocks: vec![caption],
            context: Default::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        slot.displayed_copy.borrow_mut().displayed = snapshot.copy_snapshot();

        slot.window.set_screen_view_mode(3);
        assert_eq!(
            slot.displayed_copy
                .borrow()
                .contents(&slot.window, ScreenCopyMode::Selected)
                .as_deref(),
            Some("RGB-подсветка")
        );
        #[cfg(debug_assertions)]
        {
            use i_slint_backend_testing::ElementHandle;
            use slint::{ComponentHandle, LogicalSize};

            slot.window.set_screen_image_content_width(348.0);
            slot.window.set_screen_image_content_height(100.0);
            slot.window.set_screen_total_content_height(100.0);
            slot.window.set_screen_has_overflow_pairs(true);
            slot.window.show().unwrap();
            slot.window
                .window()
                .set_size(LogicalSize::new(380.0, 320.0));
            for label in ["RGB light", "RGB-подсветка"] {
                assert!(
                    ElementHandle::find_by_accessible_label(&*slot.window, label)
                        .next()
                        .is_some()
                );
            }
        }
        slot.window.set_screen_view_mode(0);
        assert_eq!(
            slot.displayed_copy
                .borrow()
                .contents(&slot.window, ScreenCopyMode::Selected)
                .as_deref(),
            Some("RGB-подсветка")
        );
    }

    #[test]
    fn close_result_releases_lookup_before_editor_cleanup_and_retirement() {
        i_slint_backend_testing::init_no_event_loop();
        let registry = RefCell::new(ScreenResultWindowRegistry::default());
        let first_request = RequestId::new();
        let first = ScreenResultWindowSlot::test_slot(first_request, 51);
        registry.borrow_mut().insert(first.clone());
        let editor_closed = Cell::new(false);

        let closed = retire_screen_result_slot_by_handle(&registry, 51, || {
            assert!(registry.try_borrow_mut().is_ok());
            editor_closed.set(true);
        });
        assert_eq!(closed, Some(first_request));
        assert!(editor_closed.get());
        assert!(registry.borrow().slot_for_request(first_request).is_none());
        assert_eq!(first.test_retire_count(), 1);

        let second_request = RequestId::new();
        registry
            .borrow_mut()
            .insert(ScreenResultWindowSlot::test_slot(second_request, 52));
        assert_eq!(
            retire_screen_result_slot_by_handle(&registry, 52, || {}),
            Some(second_request)
        );
        assert!(registry.borrow().slot_for_request(second_request).is_none());
    }

    #[test]
    fn a_new_capture_keeps_the_editor_host_pinned_results_and_active_exports() {
        i_slint_backend_testing::init_no_event_loop();
        let editor = ScreenResultWindowSlot::test_slot(RequestId::new(), 61);
        let pinned = ScreenResultWindowSlot::test_slot(RequestId::new(), 62);
        pinned.set_test_pinned(true);
        let unpinned = ScreenResultWindowSlot::test_slot(RequestId::new(), 63);
        let saving = ScreenResultWindowSlot::test_slot(RequestId::new(), 64);
        saving.window.set_screen_saving_file(true);
        let mut registry = ScreenResultWindowRegistry::default();
        for slot in [&editor, &pinned, &unpinned, &saving] {
            registry.insert(slot.clone());
        }

        assert_eq!(
            registry.retire_unpinned_except(Some(editor.request_id()), "superseded"),
            vec![unpinned.request_id()]
        );
        assert_eq!(unpinned.test_retire_count(), 1);
        assert!(registry.slot_by_handle(editor.handle()).is_some());
        assert!(registry.slot_by_handle(pinned.handle()).is_some());
        assert!(registry.slot_by_handle(saving.handle()).is_some());
        assert_eq!(
            registry.retire_unpinned_except(None, "superseded"),
            vec![editor.request_id()]
        );
        assert!(registry.slot_by_handle(pinned.handle()).is_some());
        assert!(registry.slot_by_handle(saving.handle()).is_some());

        saving.window.set_screen_saving_file(false);
        assert_eq!(
            registry.retire_unpinned_except(None, "superseded"),
            vec![saving.request_id()]
        );
    }

    #[test]
    fn replacement_detaches_old_commands_and_retires_only_its_own_visible_predecessor() {
        i_slint_backend_testing::init_no_event_loop();
        let mut registry = ScreenResultWindowRegistry::default();
        let old = ScreenResultWindowSlot::test_slot(RequestId::new(), 81);
        let pending = ScreenResultWindowSlot::test_slot(RequestId::new(), 82);
        let latest = ScreenResultWindowSlot::test_slot(RequestId::new(), 83);
        let unrelated = ScreenResultWindowSlot::test_slot(RequestId::new(), 84);
        let owner = super::ScreenCopyOwner {
            request_id: old.request_id(),
            retired: std::sync::Arc::clone(&old.retired),
        };
        registry.insert(old.clone());
        registry.insert(unrelated.clone());
        registry.start_handoff(&old, &pending, true);
        assert!(registry.slot_by_handle(old.handle()).is_none());
        assert!(owner.current_slot(&registry).is_none());
        assert_eq!(old.test_retire_count(), 0);
        registry.start_handoff(&pending, &latest, false);
        registry.finish_handoff(pending.request_id(), "stale_reveal");
        assert_eq!(pending.test_retire_count(), 1);
        assert_eq!(old.test_retire_count(), 0);
        registry.retire(latest.request_id(), "cancel_before_reveal");
        assert_eq!(old.test_retire_count(), 1);
        assert_eq!(latest.test_retire_count(), 1);
        assert_eq!(unrelated.test_retire_count(), 0);
    }

    #[test]
    fn replacement_reveal_and_expiry_retire_only_the_matching_predecessor() {
        i_slint_backend_testing::init_no_event_loop();
        let mut registry = ScreenResultWindowRegistry::default();
        let parent = ScreenResultWindowSlot::test_slot(RequestId::new(), 85);
        let target = ScreenResultWindowSlot::test_slot(RequestId::new(), 86);
        let other = ScreenResultWindowSlot::test_slot(RequestId::new(), 87);
        let retry = ScreenResultWindowSlot::test_slot(RequestId::new(), 88);
        let stored_capture = RequestId::new();
        parent.capture_id.set(stored_capture);
        registry.insert(parent.clone());
        registry.insert(other.clone());
        registry.start_handoff(&parent, &target, true);
        registry.start_handoff(&other, &retry, true);
        registry.expire_predecessor_pixels(stored_capture);
        assert_eq!(parent.test_retire_count(), 1);
        assert_eq!(other.test_retire_count(), 0);
        assert!(registry.slot_by_handle(target.handle()).is_some());
        registry.finish_handoff(retry.request_id(), "replacement_presented");
        assert_eq!(other.test_retire_count(), 1);
        assert_eq!(retry.test_retire_count(), 0);
        assert!(registry.predecessors.is_empty());
    }

    #[test]
    fn replacement_restores_mode_selection_by_id_pin_and_both_scroll_axes() {
        use crate::ScreenBlockOverlay;
        use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};
        i_slint_backend_testing::init_no_event_loop();
        let old = ScreenResultWindowSlot::test_slot(RequestId::new(), 91);
        let next = ScreenResultWindowSlot::test_slot(RequestId::new(), 92);
        let shape = |window: &crate::ScreenTranslationWindow, ids: [&str; 2]| {
            window.set_screen_content_width(420.);
            window.set_screen_content_height(312.);
            window.show().unwrap();
            window.window().set_size(LogicalSize::new(420., 350.));
            window.set_screen_image_content_width(800.);
            window.set_screen_total_content_height(900.);
            window.set_screen_blocks(ModelRc::new(VecModel::from(
                ids.map(|id| ScreenBlockOverlay {
                    block_id: id.into(),
                    ..Default::default()
                })
                .to_vec(),
            )));
        };
        shape(&old.window, ["first", "second"]);
        old.window.set_screen_view_mode(2);
        old.window.set_screen_selected_block(1);
        old.set_test_pinned(true);
        old.window.invoke_screen_restore_scroll(115., 270.);
        assert_eq!(old.window.get_screen_scroll_offset(), 270.);
        let state = old.replacement_view();
        shape(&next.window, ["second", "first"]);
        next.inherit_view(&state);
        next.restore_selection_and_scroll(&state, None);
        assert_eq!(next.window.get_screen_view_mode(), 2);
        assert!(next.is_pinned());
        assert_eq!(next.window.get_screen_selected_block(), 0);
        assert_eq!(next.window.get_screen_scroll_x(), 115.);
        assert_eq!(next.window.get_screen_scroll_offset(), 270.);
        next.restore_selection_and_scroll(&state, Some("missing"));
        assert_eq!(next.window.get_screen_selected_block(), -1);
    }

    #[test]
    fn registry_owns_identity_pin_and_idempotent_retirement() {
        i_slint_backend_testing::init_no_event_loop();
        let compact_source = include_str!("../ui/app.slint");
        assert!(
            !compact_source.contains("screen-image-active"),
            "compact TranslationPreview must not own screenshot state"
        );
        let request_id = RequestId::new();
        let slot = ScreenResultWindowSlot::test_slot(request_id, 41);
        let mut registry = ScreenResultWindowRegistry::default();

        registry.insert(slot.clone());

        assert_eq!(registry.slot_for_request(request_id).unwrap().handle(), 41);
        assert_eq!(
            registry.slot_by_handle(41).unwrap().request_id(),
            request_id
        );
        let component_id = slot.component_id();

        slot.set_test_pinned(true);
        assert_eq!(slot.handle(), 41);
        assert_eq!(slot.component_id(), component_id);
        assert!(slot.is_pinned());

        slot.set_test_pinned(false);
        assert_eq!(slot.handle(), 41);
        assert_eq!(slot.component_id(), component_id);
        assert!(!slot.is_pinned());

        assert!(registry.retire(request_id, "close").is_some());
        for reason in ["expiry", "delete_all", "supersede", "shutdown"] {
            assert!(registry.retire(request_id, reason).is_none());
        }
        assert_eq!(slot.test_retire_count(), 1);
    }

    #[cfg(windows)]
    fn native_test_slot() -> (ScreenResultWindowSlot, windows_sys::Win32::Foundation::HWND) {
        i_slint_backend_testing::init_no_event_loop();
        create_native_test_slot()
    }

    #[cfg(windows)]
    fn create_native_test_slot() -> (ScreenResultWindowSlot, windows_sys::Win32::Foundation::HWND) {
        use std::{
            ptr::null_mut,
            rc::Rc,
            sync::{Arc, Mutex, atomic::AtomicBool},
        };

        use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WS_OVERLAPPEDWINDOW};

        use super::ScreenTranslationWindow;

        let class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
        let native = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                180,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        assert!(!native.is_null());
        let handle = native as usize as u64;
        let window = Rc::new(ScreenTranslationWindow::new().unwrap());
        let presenter = crate::overlay_presenter::test_utils::attached_presenter(handle);
        rust_platform_windows::configure_screen_result_window(handle, false).unwrap();
        rust_platform_windows::conceal_overlay_window(handle).unwrap();
        let slot = ScreenResultWindowSlot {
            window,
            displayed_copy: Default::default(),
            presenter: Some(presenter),
            request_id: RequestId::new(),
            native_handle: Rc::new(Cell::new(handle)),
            attached: Rc::new(Cell::new(true)),
            shown: Rc::new(Cell::new(true)),
            pinned: Rc::new(Cell::new(false)),
            retired: Arc::new(AtomicBool::new(false)),
            capture_id: Rc::new(Cell::new(RequestId::new())),
            inherited_pose: Default::default(),
            inherited_scroll: Default::default(),
            retire_count: Rc::new(Cell::new(0)),
            presentation_anchor: Arc::new(Mutex::new(None)),
            attachment_failure: Rc::new(Cell::new(None)),
        };
        (slot, native)
    }

    #[cfg(windows)]
    fn clean_up_native_test_slot(
        slot: &ScreenResultWindowSlot,
        native: windows_sys::Win32::Foundation::HWND,
    ) {
        use slint::ComponentHandle;
        slot.presenter
            .as_ref()
            .unwrap()
            .retire(slot.window.window(), "test_cleanup");
        rust_platform_windows::clear_screen_result_window_mode(slot.handle());
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(native) };
    }

    #[cfg(windows)]
    #[test]
    fn delayed_attachment_failure_cannot_retire_a_successful_later_presentation() {
        let (slot, native) = native_test_slot();
        let failed_attempt = slot.record_attachment_failure();
        assert!(slot.is_current_attachment_failure(failed_attempt));

        super::present_screen_result(
            &slot,
            rust_protocol::PhysicalRect {
                x: 100,
                y: 100,
                width: 200,
                height: 100,
            },
        )
        .expect("a later attached presentation succeeds");

        assert!(
            !slot.is_current_attachment_failure(failed_attempt),
            "the delayed pre-attachment error must not retire the successful newer presentation"
        );
        clean_up_native_test_slot(&slot, native);
    }

    #[cfg(windows)]
    #[test]
    fn attachment_error_after_prepare_preserves_the_failed_presentation_ticket() {
        use slint::ComponentHandle;
        let (slot, native) = native_test_slot();
        let anchor = rust_protocol::PhysicalRect {
            x: 100,
            y: 100,
            width: 200,
            height: 100,
        };
        super::present_screen_result(&slot, anchor).unwrap();
        let presenter = slot.presenter.as_ref().unwrap();
        let ticket = presenter.pending_ticket().unwrap();
        presenter.abort_prepare(
            slot.window.window(),
            ticket,
            "test",
            "failed after attachment",
        );

        let super::RuntimeEvent::ScreenResultPresentationFailed {
            presentation,
            attachment_attempt,
            ..
        } = super::attachment_failure_event(&slot, anchor, "failed after attachment".into())
        else {
            panic!("expected a presentation failure");
        };
        assert_eq!(
            presentation,
            Some(ticket),
            "the post-attachment failure must retain its presenter generation"
        );
        assert_eq!(attachment_attempt, None);
        clean_up_native_test_slot(&slot, native);
    }

    #[cfg(windows)]
    #[test]
    fn replacement_restores_user_native_rectangle_after_prepare_parks_the_successor() {
        use windows_sys::Win32::{
            Foundation::RECT,
            UI::WindowsAndMessaging::{GetWindowRect, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos},
        };
        let (mut slot, native) = native_test_slot();
        let handle = slot.handle();
        slot.presenter = Some(crate::overlay_presenter::test_utils::presented_presenter(
            handle,
        ));
        assert_ne!(
            unsafe {
                SetWindowPos(
                    native,
                    std::ptr::null_mut(),
                    114,
                    135,
                    529,
                    381,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
            },
            0
        );
        rust_platform_windows::reveal_overlay_window(handle).unwrap();
        let state = slot.replacement_view();
        let (position, size) = state.pose.expect("observed native rectangle");
        assert_eq!(
            (position.x, position.y, size.width, size.height),
            (114, 135, 529, 381)
        );
        slot.presenter = Some(crate::overlay_presenter::test_utils::attached_presenter(
            handle,
        ));
        slot.inherit_view(&state);
        super::present_screen_result(
            &slot,
            rust_protocol::PhysicalRect {
                x: 440,
                y: 410,
                width: 200,
                height: 100,
            },
        )
        .unwrap();
        let mut rect = RECT::default();
        assert_ne!(unsafe { GetWindowRect(native, &mut rect) }, 0);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (114, 135, 643, 516)
        );
        assert!(slot.presenter.as_ref().unwrap().pending_ticket().is_some());
        clean_up_native_test_slot(&slot, native);
    }

    #[cfg(windows)]
    #[test]
    fn replacement_keeps_user_bounds_when_capture_has_cloaked_the_presented_hwnd() {
        use rust_platform_windows::{
            restore_screen_result_window_bounds, reveal_overlay_window, visible_overlay_bounds,
        };
        use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::GetWindowRect};

        let (mut old, old_hwnd) = native_test_slot();
        let (next, next_hwnd) = create_native_test_slot();
        assert_ne!(old_hwnd, next_hwnd);
        let old_handle = old.handle();
        old.presenter = Some(crate::overlay_presenter::test_utils::presented_presenter(
            old_handle,
        ));
        restore_screen_result_window_bounds(old_handle, (137, 159), (517, 373)).unwrap();
        reveal_overlay_window(old_handle).unwrap();
        let expected = [137, 159, 654, 532];
        assert_eq!(visible_overlay_bounds(old_handle).unwrap(), Some(expected));

        let capture = crate::overlay_presenter::PhysicalCapture::begin();
        old.presenter
            .as_ref()
            .unwrap()
            .cloak_for_capture()
            .unwrap()
            .unwrap();
        assert!(old.is_presented());
        assert_eq!(visible_overlay_bounds(old_handle).unwrap(), None);
        let state = old.replacement_view();
        let (position, size) = state
            .pose
            .expect("the temporary capture cloak preserves physical bounds");
        assert_eq!(
            (position.x, position.y, size.width, size.height),
            (137, 159, 517, 373)
        );
        next.inherit_view(&state);
        super::present_screen_result(
            &next,
            rust_protocol::PhysicalRect {
                x: 820,
                y: 640,
                width: 125,
                height: 65,
            },
        )
        .unwrap();
        let mut rect = RECT::default();
        assert_ne!(unsafe { GetWindowRect(next_hwnd, &mut rect) }, 0);
        assert_eq!([rect.left, rect.top, rect.right, rect.bottom], expected);
        assert_eq!(visible_overlay_bounds(next.handle()).unwrap(), None);
        drop(capture);
        clean_up_native_test_slot(&next, next_hwnd);
        clean_up_native_test_slot(&old, old_hwnd);
    }

    #[cfg(windows)]
    #[test]
    fn live_result_refresh_keeps_visible_hwnd_and_user_geometry() {
        use slint::{ComponentHandle, LogicalSize};
        use windows_sys::Win32::{
            Foundation::RECT,
            UI::WindowsAndMessaging::{
                GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
            },
        };
        let (mut slot, native) = native_test_slot();
        let handle = slot.handle();
        slot.presenter = Some(crate::overlay_presenter::test_utils::presented_presenter(
            handle,
        ));
        slot.window.set_prepared(true);
        super::pin_screen_result(&slot, true).unwrap();
        slot.window.set_screen_view_mode(2);
        slot.window
            .window()
            .set_size(LogicalSize::new(620.0, 450.0));
        let user_size = slot.window.window().size();
        assert_ne!(
            unsafe {
                SetWindowPos(
                    native,
                    std::ptr::null_mut(),
                    140,
                    160,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                )
            },
            0
        );
        rust_platform_windows::reveal_overlay_window(handle).unwrap();

        let rect = || {
            let mut rect = RECT::default();
            assert_ne!(unsafe { GetWindowRect(native, &mut rect) }, 0);
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        let user_rect = rect();
        let anchor = rust_protocol::PhysicalRect {
            x: 440,
            y: 410,
            width: 200,
            height: 100,
        };
        let states = [(true, ""), (false, ""), (false, "Translation failed")];
        let outcomes = states.map(|(translating, notice)| {
            slot.window.set_screen_translating(translating);
            slot.window.set_screen_translation_notice(notice.into());
            super::present_screen_result(&slot, anchor).unwrap();
            (
                rust_platform_windows::overlay_window_is_cloaked(handle).unwrap(),
                slot.presenter.as_ref().unwrap().pending_ticket(),
                rect(),
                slot.window.window().size(),
            )
        });
        clean_up_native_test_slot(&slot, native);

        for (cloaked, pending, after_rect, after_size) in outcomes {
            assert!(!cloaked, "live refresh concealed a presented HWND");
            assert!(
                pending.is_none(),
                "live refresh restarted its initial frame gate"
            );
            assert_eq!(
                after_rect, user_rect,
                "live refresh moved the HWND back to the capture"
            );
            assert_eq!(
                after_size, user_size,
                "live refresh discarded a user resize"
            );
        }
        assert!(slot.is_pinned());
        assert_eq!(slot.window.get_screen_view_mode(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn first_result_is_positioned_on_screen_after_prepare_parks_the_window() {
        use super::present_attached;
        use rust_protocol::PhysicalRect;
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

        let (slot, native) = native_test_slot();

        present_attached(
            &slot,
            PhysicalRect {
                x: 100,
                y: 100,
                width: 200,
                height: 100,
            },
        )
        .unwrap();
        slot.window
            .set_screen_translation_notice("Translation completed before the first frame".into());
        assert!(
            present_attached(
                &slot,
                PhysicalRect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 100
                },
            )
            .is_ok(),
            "a content update while the first frame is pending must reuse that presentation"
        );
        let mut rect = RECT::default();
        assert_ne!(unsafe { GetWindowRect(native, &mut rect) }, 0);
        assert!(
            rect.left >= 0 && rect.top >= 0,
            "result remained parked at ({}, {})",
            rect.left,
            rect.top
        );

        clean_up_native_test_slot(&slot, native);
    }
}
