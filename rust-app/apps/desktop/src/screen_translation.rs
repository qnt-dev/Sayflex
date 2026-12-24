#[cfg(feature = "screen-translation")]
use std::{
    borrow::Cow,
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use rust_platform_windows::{
    region_selection::{MonitorRegion, PointerEvent, RegionSelectionMonitor},
    screen_capture::{CaptureBackendKind, CaptureError, DesktopCapture},
};
use rust_protocol::{InputHostCommand, PhysicalRect, RequestId};
#[cfg(feature = "screen-translation")]
use rust_protocol::{
    ScreenBlockId, ScreenTextBlock, ScreenTranslationDirection, SourceContext,
    TranslatedScreenBlock, TranslationBackendCapabilities, TranslationLanguage,
};
use slint::winit_030::WinitWindowAccessor;
use slint::{
    ComponentHandle, Image, PhysicalPosition, PhysicalSize, Rgba8Pixel, SharedPixelBuffer, Timer,
    TimerMode,
};

#[cfg(feature = "screen-translation")]
use crate::screen_result::{
    DocumentError, ScreenResultSnapshot, ScreenTranslationDocument, UserTranslationEdit,
};
#[cfg(feature = "screen-translation")]
use crate::screenshot_store::{
    RestoredScreenTranslation, ScreenshotMetadata, ScreenshotStore, ScreenshotStoreError,
};
#[cfg(feature = "screen-translation")]
use crate::translator_status::ScreenUnavailableProvider;
use crate::{
    RuntimeEvent, ScreenRegionOverlay, dispatch_runtime_event,
    overlay_presenter::{OverlayContract, OverlayPresenter},
    worker_supervisor::Workers,
};
#[cfg(feature = "screen-translation")]
use rust_platform_windows::{WindowInventory, screen_capture::RgbaFrame};

/// A selection ends after this long without any pointer activity...
const SELECTION_IDLE_SECONDS: u64 = 15;
/// ...and after this long in total. The fixed 15 s limit cut off people who
/// stopped to read before dragging (7 of 44 real requests).
const SELECTION_MAX_SECONDS: u64 = 120;
/// Pointer activity re-arms the idle limit at most this often.
const SELECTION_REARM_INTERVAL: Duration = Duration::from_secs(1);
const SURFACE_READY_DEADLINE: Duration = Duration::from_millis(2_500);
const SURFACE_READY_RETRY: Duration = Duration::from_millis(16);
const SELECTION_LAYOUT_CHANGED: &str = "the desktop layout changed during selection";

/// The first picture for the selection normally takes less than half a second.
/// After this long, a display driver holds the capture thread.
#[cfg(feature = "screen-translation")]
pub(crate) const SCREEN_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs work on a background thread whose result the UI waits for. A panic
/// becomes `panicked`, so the caller always has a result to report.
#[cfg(feature = "screen-translation")]
pub(crate) fn result_or_panic<T, E>(
    panicked: impl Into<E>,
    work: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| Err(panicked.into()))
}

#[cfg(feature = "screen-translation")]
#[derive(Debug)]
pub(crate) struct PreparedScreenBlocks {
    pub(crate) blocks: Vec<ScreenTextBlock>,
    /// Blocks with text that stay untranslated because the capture is too dense.
    pub(crate) left_out: usize,
}

/// Fits the recognized blocks into one translation request. The worker refuses
/// a request with more than [`rust_protocol::MAX_SCREEN_BLOCKS`] as a whole.
///
/// Blocks without letters need no translation and stay visible in the picture,
/// so they go first. A capture within the limit keeps them: the layout uses
/// them as obstacles, and the user can copy them.
#[cfg(feature = "screen-translation")]
pub(crate) fn prepare_screen_blocks(mut blocks: Vec<ScreenTextBlock>) -> PreparedScreenBlocks {
    let has_letters = |block: &ScreenTextBlock| block.source_text.chars().any(char::is_alphabetic);
    if blocks.len() > rust_protocol::MAX_SCREEN_BLOCKS && blocks.iter().any(has_letters) {
        blocks.retain(has_letters);
    }
    let left_out = blocks
        .iter()
        .skip(rust_protocol::MAX_SCREEN_BLOCKS)
        .filter(|block| has_letters(block))
        .count();
    blocks.truncate(rust_protocol::MAX_SCREEN_BLOCKS);
    PreparedScreenBlocks { blocks, left_out }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "screen-translation"), allow(dead_code))]
pub(crate) enum ScreenTranslationStage {
    Selecting,
    Recognizing,
    Translating,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveScreenTranslation {
    request_id: RequestId,
    anchor: Option<PhysicalRect>,
    stage: ScreenTranslationStage,
    last_progress: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenTranslationCancellation {
    Ocr(RequestId),
    Translation(RequestId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenTranslationBegin {
    Started(Option<ScreenTranslationCancellation>),
    AlreadySelecting { active_request_id: RequestId },
}

/// Owns only request identity and geometry. Captured pixels deliberately never
/// enter this state machine, so replacing, completing, pinning, or dismissing a
/// request cannot retain a screenshot by accident.
#[derive(Debug, Default)]
pub(crate) struct ScreenTranslationFlow {
    active: Option<ActiveScreenTranslation>,
}

/// Canonical owner of the screen-translation request after the native
/// selection surface has identified it.  Pixel buffers, captured-window
/// evidence, OCR context, the editable document and partial translations all
/// share the same request identity here, instead of being mirrored across
/// `main.rs` maps.
#[derive(Default)]
pub(crate) struct ScreenTranslationCoordinator {
    flow: ScreenTranslationFlow,
    #[cfg(feature = "screen-translation")]
    pending_crops: HashMap<RequestId, Arc<RgbaFrame>>,
    #[cfg(feature = "screen-translation")]
    pending_inventories: HashMap<RequestId, WindowInventory>,
    #[cfg(feature = "screen-translation")]
    pending_contexts: HashMap<RequestId, SourceContext>,
    #[cfg(feature = "screen-translation")]
    documents: HashMap<RequestId, ScreenTranslationDocument>,
    #[cfg(feature = "screen-translation")]
    partials: HashMap<RequestId, (u64, HashMap<ScreenBlockId, String>)>,
    #[cfg(feature = "screen-translation")]
    languages: HashMap<RequestId, ScreenTranslationDirection>,
    #[cfg(feature = "screen-translation")]
    requested_targets: HashMap<RequestId, rust_protocol::TranslationLanguage>,
    #[cfg(feature = "screen-translation")]
    queued_partial_refresh: Option<RequestId>,
    #[cfg(feature = "screen-translation")]
    checkpoint: Option<ScreenCheckpointSchedule>,
    #[cfg(feature = "screen-translation")]
    discard_checkpoint: Option<Box<dyn Fn(ScreenCheckpoint)>>,
}

#[cfg(feature = "screen-translation")]
pub(crate) type ScreenCheckpoint = (
    ScreenResultSnapshot,
    Option<ScreenTranslationDirection>,
    usize,
    Option<TranslationLanguage>,
);

#[cfg(feature = "screen-translation")]
type ScreenSnapshotTask = Box<dyn FnOnce() + Send>;

#[cfg(feature = "screen-translation")]
struct ScreenSnapshotWorker {
    sender: std::sync::mpsc::Sender<ScreenSnapshotTask>,
    thread: std::thread::JoinHandle<()>,
}

/// Reads and writes for restoration run in the order the Slint thread submitted them.
#[cfg(feature = "screen-translation")]
#[derive(Default)]
pub(crate) struct ScreenSnapshotIo {
    worker: std::cell::RefCell<Option<ScreenSnapshotWorker>>,
}

#[cfg(feature = "screen-translation")]
impl ScreenSnapshotIo {
    fn submit(&self, task: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let mut worker = self.worker.borrow_mut();
        if worker.is_none() {
            let (sender, receiver) = std::sync::mpsc::channel::<ScreenSnapshotTask>();
            let thread = std::thread::Builder::new()
                .name("screen-snapshot-io".into())
                .spawn(move || {
                    for task in receiver {
                        // One failed picture must not end the storage of the
                        // others. The panic hook has already logged it.
                        let _ = catch_unwind(AssertUnwindSafe(task));
                    }
                })?;
            *worker = Some(ScreenSnapshotWorker { sender, thread });
        }
        worker
            .as_ref()
            .unwrap()
            .sender
            .send(Box::new(task))
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "screen snapshot worker stopped",
                )
            })
    }

    pub(crate) fn persist_initial(
        &self,
        store: Arc<ScreenshotStore>,
        document: &ScreenTranslationDocument,
        crop: Arc<RgbaFrame>,
        requested_target: Option<TranslationLanguage>,
    ) {
        let request_id = document.request_id();
        let rect = document.crop_rect();
        let metadata = ScreenshotMetadata {
            request_id,
            revision: document.revision(),
            checkpoint_blocks: None,
            route_capabilities: None,
            unavailable_provider: None,
            crop_x: rect.x,
            crop_y: rect.y,
            width: rect.width,
            height: rect.height,
            blocks: document.source_blocks(),
            translations: Vec::new(),
            context: document.context.clone(),
            source_language: None,
            source_uncertain: false,
            target_language: requested_target,
            created_unix_ms: document.created_unix_ms,
            expires_unix_ms: document.expires_unix_ms,
            crop_filename: String::new(),
        };
        if let Err(error) = self.submit(move || match store.persist_crop(metadata, &crop) {
            Ok(_) => {
                let report = store.cleanup(crate::unix_ms());
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_snapshot request={request_id} result=stored cleanup_removed={} cleanup_errors={}",
                    report.removed_entries + report.removed_orphans, report.error_count
                ));
                for request_id in report.removed_request_ids {
                    dispatch_runtime_event(RuntimeEvent::ScreenPixelsExpired { request_id });
                }
            }
            Err(error) => rust_app_core::diagnostics::log_line(&format!(
                "screen_snapshot request={request_id} result=failed error={error}"
            )),
        }) {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_snapshot request={request_id} result=initial_submit_failed error={error}"
            ));
        }
    }

    pub(crate) fn persist_checkpoint(
        &self,
        store: Arc<ScreenshotStore>,
        (snapshot, direction, blocks, requested_target): ScreenCheckpoint,
    ) {
        let request_id = snapshot.request_id;
        if let Err(error) = self.submit(move || {
            if let Err(error) =
                store.persist_snapshot_version(&snapshot, direction, requested_target, Some(blocks))
            {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_snapshot request={request_id} result=checkpoint_failed error={error}"
                ));
            }
        }) {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_snapshot request={request_id} result=checkpoint_submit_failed error={error}"
            ));
        }
    }

    pub(crate) fn persist_completed(
        &self,
        store: Arc<ScreenshotStore>,
        snapshot: ScreenResultSnapshot,
        direction: Option<ScreenTranslationDirection>,
        requested_target: Option<TranslationLanguage>,
    ) {
        let request_id = snapshot.request_id;
        if let Err(error) = self.submit(move || {
            match store.persist_snapshot_version(&snapshot, direction, requested_target, None) {
                Ok(_) => rust_app_core::diagnostics::log_line(&format!(
                    "screen_snapshot request={request_id} result=translations_updated"
                )),
                Err(error) => rust_app_core::diagnostics::log_line(&format!(
                    "screen_snapshot request={request_id} result=translation_update_failed error={error}"
                )),
            }
        }) {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_snapshot request={request_id} result=translation_update_submit_failed error={error}"
            ));
        }
    }

    pub(crate) fn open_latest(
        &self,
        store: Arc<ScreenshotStore>,
        on_loaded: impl FnOnce(Result<Option<RestoredScreenTranslation>, ScreenshotStoreError>)
        + Send
        + 'static,
    ) -> std::io::Result<()> {
        self.submit(move || {
            on_loaded(result_or_panic(
                std::io::Error::other("reading the stored screenshots panicked"),
                || store.load_latest_result(crate::unix_ms()),
            ));
        })
    }
}

#[cfg(feature = "screen-translation")]
impl Drop for ScreenSnapshotIo {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get_mut().take() {
            drop(worker.sender);
            let _ = worker.thread.join();
        }
    }
}

#[cfg(feature = "screen-translation")]
struct ScreenCheckpointSchedule {
    request_id: RequestId,
    queued: bool,
    submitted_blocks: usize,
}

#[cfg_attr(not(feature = "screen-translation"), allow(dead_code))]
impl ScreenTranslationCoordinator {
    pub(crate) fn begin(&mut self, request_id: RequestId) -> ScreenTranslationBegin {
        let result = self.flow.begin(request_id);
        if let ScreenTranslationBegin::Started(Some(cancelled)) = result {
            self.discard_request(cancelled.request_id());
        }
        result
    }

    pub(crate) fn selected(&mut self, request_id: RequestId, anchor: PhysicalRect) -> bool {
        self.flow.selected(request_id, anchor)
    }

    pub(crate) fn recognized(&mut self, request_id: RequestId) -> Option<PhysicalRect> {
        self.flow.recognized(request_id)
    }

    pub(crate) fn complete(&mut self, request_id: RequestId) -> Option<PhysicalRect> {
        let anchor = self.flow.complete(request_id)?;
        #[cfg(feature = "screen-translation")]
        self.take_partial_refresh(request_id);
        #[cfg(feature = "screen-translation")]
        let _ = self
            .checkpoint
            .take_if(|checkpoint| checkpoint.request_id == request_id);
        #[cfg(feature = "screen-translation")]
        if let Some(document) = self.documents.get_mut(&request_id) {
            let partials = self
                .partials
                .get(&request_id)
                .filter(|(revision, _)| *revision == document.revision())
                .map(|(_, partials)| {
                    recoverable_partials(
                        document,
                        partials,
                        self.languages.contains_key(&request_id),
                    )
                });
            match document.retain_interrupted_translation(partials.as_deref()) {
                Ok(true) => {
                    self.partials.remove(&request_id);
                }
                Ok(false) => {}
                Err(error) => rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=retain_partial result=failed error={error:?}"
                )),
            }
        }
        Some(anchor)
    }

    pub(crate) fn anchor(&self, request_id: RequestId) -> Option<PhysicalRect> {
        self.flow.anchor(request_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn mark_provider_unavailable(
        &mut self,
        request_id: RequestId,
        provider: ScreenUnavailableProvider,
    ) {
        if let Some(document) = self.documents.get_mut(&request_id) {
            document.mark_provider_unavailable(provider);
        }
    }

    pub(crate) fn is_recognizing(&self, request_id: RequestId) -> bool {
        self.flow.is_recognizing(request_id)
    }

    pub(crate) fn is_selecting(&self, request_id: RequestId) -> bool {
        self.flow.is_selecting(request_id)
    }

    pub(crate) fn has_active_work(&self) -> bool {
        self.flow
            .active
            .is_some_and(|active| active.stage != ScreenTranslationStage::Complete)
    }

    pub(crate) fn is_active_work_request(&self, request_id: RequestId) -> bool {
        self.flow.active.is_some_and(|active| {
            active.request_id == request_id && active.stage != ScreenTranslationStage::Complete
        })
    }

    pub(crate) fn is_working(&self) -> bool {
        self.flow
            .active
            .is_some_and(|active| active.stage != ScreenTranslationStage::Complete)
    }

    pub(crate) fn translation_is_stalled(&self, budget: Duration) -> bool {
        self.flow.active.is_some_and(|active| {
            active.stage == ScreenTranslationStage::Translating
                && active
                    .last_progress
                    .is_some_and(|last| last.elapsed() >= budget)
        })
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn note_translation_progress(&mut self, request_id: RequestId) {
        if let Some(active) = self.flow.active.as_mut().filter(|active| {
            active.request_id == request_id && active.stage == ScreenTranslationStage::Translating
        }) {
            active.last_progress = Some(Instant::now());
        }
    }

    fn active_translation(&self) -> Option<(RequestId, PhysicalRect)> {
        let active = self
            .flow
            .active
            .filter(|active| active.stage == ScreenTranslationStage::Translating)?;
        Some((active.request_id, active.anchor?))
    }

    pub(crate) fn close(&mut self, request_id: RequestId) -> Option<ScreenTranslationCancellation> {
        let cancellation = self.flow.close(request_id);
        self.discard_request(request_id);
        cancellation
    }

    pub(crate) fn pin_completed(&mut self, request_id: RequestId) -> bool {
        #[cfg(not(feature = "screen-translation"))]
        return self.flow.pin_completed(request_id);
        #[cfg(feature = "screen-translation")]
        {
            if self
                .documents
                .get(&request_id)
                .and_then(|document| document.result_snapshot().ok())
                .is_none()
            {
                return false;
            }
            if self.flow.active.is_some_and(|active| {
                active.request_id == request_id && active.stage == ScreenTranslationStage::Complete
            }) {
                self.flow.active = None;
            }
            true
        }
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn store_inventory(&mut self, request_id: RequestId, inventory: WindowInventory) {
        self.pending_inventories.insert(request_id, inventory);
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn take_inventory(&mut self, request_id: RequestId) -> Option<WindowInventory> {
        self.pending_inventories.remove(&request_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn store_crop(&mut self, request_id: RequestId, crop: Arc<RgbaFrame>) {
        self.pending_crops.insert(request_id, crop);
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn take_crop(&mut self, request_id: RequestId) -> Option<Arc<RgbaFrame>> {
        self.pending_crops.remove(&request_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn store_context(&mut self, request_id: RequestId, context: SourceContext) {
        self.pending_contexts.insert(request_id, context);
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn take_context(&mut self, request_id: RequestId) -> SourceContext {
        self.pending_contexts
            .remove(&request_id)
            .unwrap_or_default()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn insert_document(&mut self, document: ScreenTranslationDocument) {
        self.documents.insert(document.request_id(), document);
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn restore_document(
        &mut self,
        document: ScreenTranslationDocument,
        direction: Option<ScreenTranslationDirection>,
    ) -> RequestId {
        self.restore_document_with_target(document, direction, None)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn restore_archived_document(
        &mut self,
        archived: RestoredScreenTranslation,
    ) -> RequestId {
        self.restore_document_with_target(
            archived.document,
            archived.direction,
            archived.requested_target,
        )
    }

    #[cfg(feature = "screen-translation")]
    fn restore_document_with_target(
        &mut self,
        document: ScreenTranslationDocument,
        direction: Option<ScreenTranslationDirection>,
        requested_target: Option<TranslationLanguage>,
    ) -> RequestId {
        if let Some(current) = self.request_for_capture(document.capture_id()) {
            // Saving runs in the background. The live document can already
            // contain newer translations or user edits than the stored copy.
            return current;
        }
        let request_id = document.request_id();
        self.documents.insert(request_id, document);
        if let Some(direction) = direction {
            self.languages.insert(request_id, direction);
        }
        self.set_requested_target(request_id, requested_target);
        request_id
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn latest_live_capture(
        &self,
        now_unix_ms: u64,
        was_deleted: impl Fn(RequestId) -> bool,
    ) -> Option<(RequestId, (u64, String))> {
        self.documents
            .values()
            .filter(|document| {
                document.has_pixels_at(now_unix_ms) && !was_deleted(document.capture_id())
            })
            .map(|document| (document.request_id(), document.capture_order()))
            .max_by(|(_, a), (_, b)| a.cmp(b))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn request_for_capture(&self, capture_id: RequestId) -> Option<RequestId> {
        self.documents
            .values()
            .find(|document| document.capture_id() == capture_id)
            .map(ScreenTranslationDocument::request_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn capture_id(&self, request_id: RequestId) -> Option<RequestId> {
        self.documents
            .get(&request_id)
            .map(ScreenTranslationDocument::capture_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn expired_reused_capture(
        &self,
        request_id: RequestId,
        now_unix_ms: u64,
    ) -> Option<RequestId> {
        let document = self.documents.get(&request_id)?;
        let capture_id = document.capture_id();
        (capture_id != request_id && !document.has_pixels_at(now_unix_ms)).then_some(capture_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn source_text(&self, request_id: RequestId) -> Option<String> {
        self.documents
            .get(&request_id)
            .map(ScreenTranslationDocument::source_text)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn active_translation_source(&self) -> Option<(RequestId, PhysicalRect, String)> {
        let (request_id, anchor) = self.active_translation()?;
        Some((request_id, anchor, self.source_text(request_id)?))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn translation_input(
        &self,
        request_id: RequestId,
    ) -> Option<(u64, Vec<ScreenTextBlock>, SourceContext)> {
        let document = self.documents.get(&request_id)?;
        Some((
            document.revision(),
            document.machine_input_blocks(),
            document.context.clone(),
        ))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn can_retry(&self, request_id: RequestId) -> bool {
        self.documents.get(&request_id).is_some_and(|document| {
            document.can_retry()
                && (self.languages.contains_key(&request_id)
                    || !document.has_translation_requiring_direction())
        })
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn begin_retry(
        &mut self,
        request_id: RequestId,
        expected_revision: u64,
        now_unix_ms: u64,
    ) -> Result<(RequestId, PhysicalRect), DocumentError> {
        if self.has_active_work() {
            return Err(DocumentError::TranslationInProgress);
        }
        // A worker can still emit cancellation after publishing its completion.
        // Give retries a fresh identity so such an event cannot close the retry.
        let retry_id = RequestId::new();
        let document = self
            .documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        let retried = document.retry(retry_id, expected_revision, now_unix_ms)?;
        let direction = self.language_direction(request_id);
        if direction.is_none() && document.has_translation_requiring_direction() {
            return Err(DocumentError::IncompleteBlock);
        }
        let target = self.requested_target(request_id);
        Ok(self.activate_new_attempt(request_id, retried, direction, target))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn begin_language_change(
        &mut self,
        request_id: RequestId,
        expected_revision: u64,
        target: Option<rust_protocol::TranslationLanguage>,
        now_unix_ms: u64,
    ) -> Result<(RequestId, PhysicalRect), DocumentError> {
        if self.has_active_work() {
            return Err(DocumentError::TranslationInProgress);
        }
        let document = self
            .documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        let translated = document.retranslate(RequestId::new(), expected_revision, now_unix_ms)?;
        Ok(self.activate_new_attempt(request_id, translated, None, target))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn ocr_edit_availability(
        &self,
        request_id: RequestId,
        block_id: &ScreenBlockId,
    ) -> (Vec<crate::screen_result::OcrSplitBoundary>, bool) {
        self.documents.get(&request_id).map_or_else(
            || (Vec::new(), false),
            |document| {
                (
                    document.ocr_split_boundaries(block_id),
                    document.can_merge_ocr_block(block_id),
                )
            },
        )
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn begin_ocr_edit(
        &mut self,
        request_id: RequestId,
        revision: u64,
        block_id: &ScreenBlockId,
        edit: crate::screen_result::OcrBlockEdit,
        now_unix_ms: u64,
    ) -> Result<(RequestId, PhysicalRect), DocumentError> {
        if self.has_active_work() {
            return Err(DocumentError::TranslationInProgress);
        }
        let document = self
            .documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        if !document.has_pixels_at(now_unix_ms) {
            return Err(DocumentError::PixelsExpired);
        }
        let direction = self
            .language_direction(request_id)
            .ok_or(DocumentError::LanguageDirectionUnavailable)?;
        let edited = document.retry_after_ocr_edit(RequestId::new(), revision, block_id, edit)?;
        Ok(self.activate_new_attempt(
            request_id,
            edited,
            Some(direction),
            Some(direction.target_language),
        ))
    }

    #[cfg(feature = "screen-translation")]
    fn activate_new_attempt(
        &mut self,
        request_id: RequestId,
        document: ScreenTranslationDocument,
        direction: Option<ScreenTranslationDirection>,
        target: Option<rust_protocol::TranslationLanguage>,
    ) -> (RequestId, PhysicalRect) {
        let anchor = document.crop_rect();
        self.discard_request(request_id);
        let request_id = self.restore_document(document, direction);
        self.set_requested_target(request_id, target);
        self.flow.active = Some(ActiveScreenTranslation {
            request_id,
            anchor: Some(anchor),
            stage: ScreenTranslationStage::Translating,
            last_progress: None,
        });
        (request_id, anchor)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn apply_partial(
        &mut self,
        request_id: RequestId,
        base_revision: u64,
        block_id: ScreenBlockId,
        translated_text: String,
        direction: Option<ScreenTranslationDirection>,
    ) -> Result<String, DocumentError> {
        let document = self
            .documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        if document.revision() != base_revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if !document.has_requested_block(&block_id) {
            return Err(DocumentError::UnknownBlockId);
        }
        if translated_text.trim().is_empty() {
            return Err(DocumentError::IncompleteBlock);
        }
        if self
            .partials
            .get(&request_id)
            .and_then(|(_, blocks)| blocks.get(&block_id))
            .is_some_and(|accepted| accepted != &translated_text)
        {
            return Err(DocumentError::ConflictingPartial);
        }
        if let Some(direction) = direction {
            if self
                .requested_target(request_id)
                .is_some_and(|target| target != direction.target_language)
            {
                return Err(DocumentError::DirectionMismatch);
            }
            let stored = self.languages.entry(request_id).or_insert(direction);
            if *stored != direction {
                return Err(DocumentError::DirectionMismatch);
            }
        }
        let (_, partials) = self
            .partials
            .entry(request_id)
            .or_insert_with(|| (base_revision, HashMap::new()));
        partials.insert(block_id, translated_text);
        Ok(document
            .source_blocks()
            .iter()
            .filter_map(|block| partials.get(&block.block_id).map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn apply_completed(
        &mut self,
        request_id: RequestId,
        base_revision: u64,
        blocks: Vec<TranslatedScreenBlock>,
        source_language: rust_protocol::TranslationLanguage,
        target_language: rust_protocol::TranslationLanguage,
        capabilities: TranslationBackendCapabilities,
    ) -> Result<ScreenTranslationProjection, DocumentError> {
        let direction = ScreenTranslationDirection {
            source_language,
            target_language,
        };
        if self
            .requested_target(request_id)
            .is_some_and(|target| target != target_language)
            || self
                .language_direction(request_id)
                .is_some_and(|accepted| accepted != direction)
        {
            return Err(DocumentError::DirectionMismatch);
        }
        let document = self
            .documents
            .get_mut(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        document.apply_reported_blocks(request_id, base_revision, blocks, capabilities)?;
        let snapshot = document.result_snapshot()?;
        let projection = ScreenTranslationProjection {
            source_text: document.source_text(),
            translated_text: snapshot
                .blocks
                .iter()
                .filter(|block| block.completion == rust_protocol::BlockCompletion::Completed)
                .map(|block| block.translation.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            revision: document.revision(),
            capabilities,
        };
        self.partials.remove(&request_id);
        self.languages.insert(request_id, direction);
        Ok(projection)
    }

    #[cfg(feature = "screen-translation")]
    #[allow(dead_code)] // Production correction callbacks are wired after visual approval in Task 14.
    pub(crate) fn save_user_edit(
        &mut self,
        request_id: RequestId,
        block_id: &ScreenBlockId,
        expected_revision: u64,
        text: String,
    ) -> Result<u64, DocumentError> {
        let document = self
            .documents
            .get_mut(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        document.save_user_edit(block_id, expected_revision, UserTranslationEdit::new(text))?;
        Ok(document.revision())
    }

    #[cfg(feature = "screen-translation")]
    #[allow(dead_code)] // Production copy callbacks are wired after visual approval in Task 14.
    pub(crate) fn copy_text(&self, request_id: RequestId) -> Result<String, DocumentError> {
        self.documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?
            .copy_text()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn result_snapshot(
        &self,
        request_id: RequestId,
    ) -> Result<
        (
            ScreenResultSnapshot,
            rust_protocol::TranslationLanguage,
            rust_protocol::TranslationLanguage,
        ),
        DocumentError,
    > {
        let snapshot = self.finished_snapshot(request_id)?;
        let direction = self
            .language_direction(request_id)
            .ok_or(DocumentError::LanguageDirectionUnavailable)?;
        Ok((
            snapshot,
            direction.source_language,
            direction.target_language,
        ))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn language_direction(
        &self,
        request_id: RequestId,
    ) -> Option<ScreenTranslationDirection> {
        self.languages.get(&request_id).copied()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn set_source_uncertain(&mut self, request_id: RequestId, uncertain: bool) {
        if let Some(document) = self.documents.get_mut(&request_id) {
            document.set_source_uncertain(uncertain);
        }
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn set_requested_target(
        &mut self,
        request_id: RequestId,
        target: Option<rust_protocol::TranslationLanguage>,
    ) {
        if let Some(target) = target {
            self.requested_targets.insert(request_id, target);
        } else {
            self.requested_targets.remove(&request_id);
        }
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn requested_target(
        &self,
        request_id: RequestId,
    ) -> Option<rust_protocol::TranslationLanguage> {
        self.requested_targets.get(&request_id).copied()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn finished_snapshot(
        &self,
        request_id: RequestId,
    ) -> Result<ScreenResultSnapshot, DocumentError> {
        self.documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?
            .result_snapshot()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn queue_partial_refresh(&mut self, request_id: RequestId) -> bool {
        if !self.is_active_work_request(request_id)
            || self.queued_partial_refresh == Some(request_id)
        {
            return false;
        }
        self.queued_partial_refresh = Some(request_id);
        true
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn take_partial_refresh(&mut self, request_id: RequestId) -> bool {
        self.queued_partial_refresh
            .take_if(|queued| *queued == request_id)
            .is_some()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn partial_result_snapshot(
        &self,
        request_id: RequestId,
    ) -> Result<ScreenResultSnapshot, DocumentError> {
        let document = self
            .documents
            .get(&request_id)
            .ok_or(DocumentError::RequestMismatch)?;
        let (base_revision, partials) = self
            .partials
            .get(&request_id)
            .ok_or(DocumentError::IncompleteBlock)?;
        if document.revision() != *base_revision {
            return Err(DocumentError::RevisionMismatch);
        }
        document.partial_snapshot(partials)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn on_discard_checkpoint(&mut self, write: impl Fn(ScreenCheckpoint) + 'static) {
        self.discard_checkpoint = Some(Box::new(write));
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn schedule_checkpoint(&mut self, request_id: RequestId) -> Option<Duration> {
        if !self.is_active_work_request(request_id) {
            return None;
        }
        let document = self.documents.get(&request_id)?;
        let (revision, partials) = self.partials.get(&request_id)?;
        if *revision != document.revision() {
            return None;
        }
        let accepted = if self.languages.contains_key(&request_id) {
            partials.len()
        } else {
            partials
                .iter()
                .filter(|(id, text)| document.is_unchanged_numeric(id, text))
                .count()
        };
        if accepted == 0 {
            return None;
        }
        if self
            .checkpoint
            .as_ref()
            .is_none_or(|checkpoint| checkpoint.request_id != request_id)
        {
            self.checkpoint = Some(ScreenCheckpointSchedule {
                request_id,
                queued: false,
                submitted_blocks: 0,
            });
        }
        let checkpoint = self.checkpoint.as_mut()?;
        if checkpoint.queued || accepted <= checkpoint.submitted_blocks {
            return None;
        }
        checkpoint.queued = true;
        Some(if checkpoint.submitted_blocks == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(250)
        })
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn take_checkpoint(
        &mut self,
        request_id: RequestId,
        now_unix_ms: u64,
    ) -> Option<ScreenCheckpoint> {
        let checkpoint = self
            .checkpoint
            .as_mut()
            .filter(|checkpoint| checkpoint.request_id == request_id && checkpoint.queued)?;
        checkpoint.queued = false;
        let submitted = checkpoint.submitted_blocks;
        // The flow may already have advanced during close or replacement. The
        // queued request ID and the partial snapshot's revision identify the
        // document until discard_request removes it; a stale timer has neither.
        let document = self.documents.get(&request_id)?;
        let (revision, partials) = self.partials.get(&request_id)?;
        if !document.has_pixels_at(now_unix_ms) || *revision != document.revision() {
            return None;
        }
        let direction = self.language_direction(request_id);
        let partials = recoverable_partials(document, partials, direction.is_some());
        let blocks = partials.len();
        if blocks <= submitted {
            return None;
        }
        let snapshot = document.partial_snapshot(&partials).ok()?;
        self.checkpoint.as_mut()?.submitted_blocks = blocks;
        Some((
            snapshot,
            direction,
            blocks,
            self.requested_target(request_id),
        ))
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn display_snapshot(
        &self,
        request_id: RequestId,
    ) -> Result<ScreenResultSnapshot, DocumentError> {
        self.partial_result_snapshot(request_id).or_else(|_| {
            if self.is_active_work_request(request_id) {
                let document = self
                    .documents
                    .get(&request_id)
                    .ok_or(DocumentError::RequestMismatch)?;
                document.partial_snapshot(&HashMap::new())
            } else {
                self.finished_snapshot(request_id)
            }
        })
    }

    #[cfg(all(test, feature = "screen-translation"))]
    fn document_has_pixels(&self, request_id: RequestId) -> bool {
        self.documents
            .get(&request_id)
            .is_some_and(ScreenTranslationDocument::has_pixels)
    }

    #[cfg(all(test, feature = "screen-translation"))]
    fn has_pending_crop(&self, request_id: RequestId) -> bool {
        self.pending_crops.contains_key(&request_id)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn expire_pixels(&mut self, now_unix_ms: u64) -> Vec<RequestId> {
        self.documents
            .iter_mut()
            .filter_map(|(request_id, document)| {
                document.expire_pixels(now_unix_ms).map(|_| *request_id)
            })
            .collect()
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn invalidate_capture_pixels(
        &mut self,
        capture_or_request: RequestId,
    ) -> (RequestId, Option<ScreenTranslationCancellation>) {
        // The store sends a capture ID; in-memory expiry sends the current attempt's ID.
        let request_id = self
            .request_for_capture(capture_or_request)
            .unwrap_or(capture_or_request);
        let Some(document) = self.documents.get_mut(&request_id) else {
            return (request_id, None);
        };
        // The timer can already have released the pixels. An active worker still needs cancelling.
        let _ = document.expire_pixels(u64::MAX);
        let cancellation = if self.is_active_work_request(request_id) {
            self.close(request_id)
        } else {
            None
        };
        (request_id, cancellation)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn discard_pending(&mut self, request_id: RequestId) {
        self.pending_crops.remove(&request_id);
        self.pending_inventories.remove(&request_id);
        self.pending_contexts.remove(&request_id);
        self.partials.remove(&request_id);
    }

    fn discard_request(&mut self, request_id: RequestId) {
        #[cfg(feature = "screen-translation")]
        {
            self.take_partial_refresh(request_id);
            if let Some(checkpoint) = self.take_checkpoint(request_id, crate::unix_ms())
                && let Some(write) = &self.discard_checkpoint
            {
                write(checkpoint);
            }
            self.discard_pending(request_id);
            self.documents.remove(&request_id);
            self.languages.remove(&request_id);
            self.requested_targets.remove(&request_id);
            let _ = self
                .checkpoint
                .take_if(|checkpoint| checkpoint.request_id == request_id);
        }
        #[cfg(not(feature = "screen-translation"))]
        let _ = request_id;
    }
}

#[cfg(feature = "screen-translation")]
fn recoverable_partials<'a>(
    document: &ScreenTranslationDocument,
    partials: &'a HashMap<ScreenBlockId, String>,
    has_direction: bool,
) -> Cow<'a, HashMap<ScreenBlockId, String>> {
    if has_direction {
        return Cow::Borrowed(partials);
    }
    // Before a route is resolved, only the worker's exact numeric pass-through
    // can survive a cancellation without committing a translation of unknown language.
    Cow::Owned(
        partials
            .iter()
            .filter(|(id, text)| document.is_unchanged_numeric(id, text))
            .map(|(id, text)| (id.clone(), text.clone()))
            .collect(),
    )
}

#[cfg(feature = "screen-translation")]
pub(crate) struct ScreenTranslationProjection {
    pub(crate) source_text: String,
    pub(crate) translated_text: String,
    pub(crate) revision: u64,
    pub(crate) capabilities: TranslationBackendCapabilities,
}

#[cfg_attr(not(feature = "screen-translation"), allow(dead_code))]
impl ScreenTranslationCancellation {
    fn request_id(self) -> RequestId {
        match self {
            Self::Ocr(request_id) | Self::Translation(request_id) => request_id,
        }
    }
}

#[cfg_attr(not(feature = "screen-translation"), allow(dead_code))]
impl ScreenTranslationFlow {
    pub(crate) fn begin(&mut self, request_id: RequestId) -> ScreenTranslationBegin {
        if let Some(active) = self
            .active
            .filter(|active| active.stage == ScreenTranslationStage::Selecting)
        {
            return ScreenTranslationBegin::AlreadySelecting {
                active_request_id: active.request_id,
            };
        }
        let cancellation = self.cancel_active_work();
        self.active = Some(ActiveScreenTranslation {
            request_id,
            anchor: None,
            stage: ScreenTranslationStage::Selecting,
            last_progress: None,
        });
        ScreenTranslationBegin::Started(cancellation)
    }

    pub(crate) fn selected(&mut self, request_id: RequestId, anchor: PhysicalRect) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.request_id == request_id)
        else {
            return false;
        };
        active.anchor = Some(anchor);
        active.stage = ScreenTranslationStage::Recognizing;
        true
    }

    pub(crate) fn recognized(&mut self, request_id: RequestId) -> Option<PhysicalRect> {
        let active = self.active.as_mut().filter(|active| {
            active.request_id == request_id && active.stage == ScreenTranslationStage::Recognizing
        })?;
        active.stage = ScreenTranslationStage::Translating;
        active.last_progress = None;
        active.anchor
    }

    pub(crate) fn complete(&mut self, request_id: RequestId) -> Option<PhysicalRect> {
        let active = self
            .active
            .as_mut()
            .filter(|active| active.request_id == request_id)?;
        active.stage = ScreenTranslationStage::Complete;
        active.anchor
    }

    pub(crate) fn anchor(&self, request_id: RequestId) -> Option<PhysicalRect> {
        self.active
            .filter(|active| active.request_id == request_id)
            .and_then(|active| active.anchor)
    }

    pub(crate) fn is_recognizing(&self, request_id: RequestId) -> bool {
        self.active.is_some_and(|active| {
            active.request_id == request_id && active.stage == ScreenTranslationStage::Recognizing
        })
    }

    pub(crate) fn is_selecting(&self, request_id: RequestId) -> bool {
        self.active.is_some_and(|active| {
            active.request_id == request_id && active.stage == ScreenTranslationStage::Selecting
        })
    }

    pub(crate) fn close(&mut self, request_id: RequestId) -> Option<ScreenTranslationCancellation> {
        if self
            .active
            .is_none_or(|active| active.request_id != request_id)
        {
            return None;
        }
        let cancellation = self.cancel_active_work();
        self.active = None;
        cancellation
    }

    #[cfg(any(test, not(feature = "screen-translation")))]
    pub(crate) fn pin_completed(&mut self, request_id: RequestId) -> bool {
        if self.active.is_some_and(|active| {
            active.request_id == request_id && active.stage == ScreenTranslationStage::Complete
        }) {
            self.active = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn cancel_active_work(&self) -> Option<ScreenTranslationCancellation> {
        let active = self.active?;
        match active.stage {
            ScreenTranslationStage::Recognizing => {
                Some(ScreenTranslationCancellation::Ocr(active.request_id))
            }
            ScreenTranslationStage::Translating => Some(
                ScreenTranslationCancellation::Translation(active.request_id),
            ),
            ScreenTranslationStage::Selecting | ScreenTranslationStage::Complete => None,
        }
    }
}

pub(crate) enum SelectionTerminal {
    Selected {
        request_id: RequestId,
        rect: PhysicalRect,
        capture: DesktopCapture,
    },
    Cancelled {
        request_id: RequestId,
    },
    Failed {
        request_id: RequestId,
        error: SelectionFailure,
    },
}

#[derive(Debug)]
pub(crate) enum SelectionFailure {
    Capture(CaptureError),
    EmptySelection,
    Runtime(String),
}

impl std::fmt::Display for SelectionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => error.fmt(formatter),
            Self::EmptySelection => formatter.write_str("the selected screen region is empty"),
            Self::Runtime(error) => formatter.write_str(error),
        }
    }
}

pub(crate) trait SelectionEnvironment {
    #[cfg(test)]
    fn capture(&mut self) -> Result<DesktopCapture, CaptureError>;
    fn set_capture_mode(&mut self, request_id: RequestId, active: bool) -> Result<(), String>;
    fn show_surfaces(&mut self, capture: &DesktopCapture) -> Result<SurfacePresentation, String>;
    fn schedule_surface_retry(&mut self, request_id: RequestId);
    fn update_selection(&mut self, selection: Option<PhysicalRect>);
    fn teardown_surfaces(&mut self);
    fn arm_watchdog(&mut self, request_id: RequestId, after: Duration);
    fn disarm_watchdog(&mut self);
    fn desktop_layout_current(&self, capture: &DesktopCapture) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SurfacePresentation {
    Ready,
    Preparing,
}

struct ActiveSelection {
    request_id: RequestId,
    capture: DesktopCapture,
    drag_origin: Option<(i32, i32)>,
    capture_mode_active: bool,
    started: Instant,
    watchdog_armed: Instant,
}

impl ActiveSelection {
    /// Time left before the selection ends: the idle limit, but never past
    /// the overall limit.
    fn watchdog_delay(&self, now: Instant) -> Duration {
        let total_left = Duration::from_secs(SELECTION_MAX_SECONDS)
            .saturating_sub(now.saturating_duration_since(self.started));
        Duration::from_secs(SELECTION_IDLE_SECONDS).min(total_left)
    }
}

pub(crate) struct ScreenSelectionCoordinator<E: SelectionEnvironment> {
    environment: E,
    active: Option<ActiveSelection>,
}

impl<E: SelectionEnvironment> ScreenSelectionCoordinator<E> {
    pub(crate) fn new(environment: E) -> Self {
        Self {
            environment,
            active: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn begin(&mut self, request_id: RequestId) -> Option<SelectionTerminal> {
        if self.active.is_some() {
            return Some(SelectionTerminal::Failed {
                request_id,
                error: SelectionFailure::Runtime(
                    "another screen selection is already active".into(),
                ),
            });
        }
        let capture = match self.environment.capture() {
            Ok(capture) => capture,
            Err(error) => {
                return Some(SelectionTerminal::Failed {
                    request_id,
                    error: SelectionFailure::Capture(error),
                });
            }
        };
        self.begin_with_capture(request_id, capture)
    }

    pub(crate) fn begin_with_capture(
        &mut self,
        request_id: RequestId,
        capture: DesktopCapture,
    ) -> Option<SelectionTerminal> {
        if self.active.is_some() {
            return Some(SelectionTerminal::Failed {
                request_id,
                error: SelectionFailure::Runtime(
                    "another screen selection is already active".into(),
                ),
            });
        }
        self.active = Some(ActiveSelection {
            request_id,
            capture,
            drag_origin: None,
            capture_mode_active: false,
            started: Instant::now(),
            watchdog_armed: Instant::now(),
        });
        self.present_active_surfaces()
    }

    pub(crate) fn surfaces_ready(&mut self, request_id: RequestId) -> Option<SelectionTerminal> {
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.request_id != request_id || active.capture_mode_active)
        {
            return None;
        }
        self.present_active_surfaces()
    }

    fn present_active_surfaces(&mut self) -> Option<SelectionTerminal> {
        let request_id = self.active.as_ref()?.request_id;
        let show_result = {
            let active = self.active.as_ref().expect("selection was just installed");
            self.environment.show_surfaces(&active.capture)
        };
        match show_result {
            Ok(SurfacePresentation::Preparing) => {
                self.environment.schedule_surface_retry(request_id);
                return None;
            }
            Ok(SurfacePresentation::Ready) => {}
            Err(error) => {
                return self.terminate(SelectionOutcome::Failed(SelectionFailure::Runtime(error)));
            }
        }
        if let Err(error) = self.environment.set_capture_mode(request_id, true) {
            return self.terminate(SelectionOutcome::Failed(SelectionFailure::Runtime(error)));
        }
        let active = self.active.as_mut().expect("selection was just installed");
        active.capture_mode_active = true;
        let now = Instant::now();
        active.watchdog_armed = now;
        let delay = active.watchdog_delay(now);
        self.environment.arm_watchdog(request_id, delay);
        None
    }

    pub(crate) fn handle_pointer(&mut self, event: PointerEvent) -> Option<SelectionTerminal> {
        let capture = &self.active.as_ref()?.capture;
        if !matches!(event, PointerEvent::Move { .. })
            && !self.environment.desktop_layout_current(capture)
        {
            return self.desktop_disconnected();
        }
        let active = self.active.as_mut()?;
        // Any pointer activity means the user is still choosing.
        let now = Instant::now();
        if now.saturating_duration_since(active.watchdog_armed) >= SELECTION_REARM_INTERVAL {
            active.watchdog_armed = now;
            let delay = active.watchdog_delay(now);
            let request_id = active.request_id;
            self.environment.arm_watchdog(request_id, delay);
        }
        let active = self.active.as_mut()?;
        match event {
            PointerEvent::Down { x, y } => {
                active.drag_origin = Some((x, y));
                self.environment.update_selection(None);
                None
            }
            PointerEvent::Move { x, y } => {
                let (origin_x, origin_y) = active.drag_origin?;
                self.environment
                    .update_selection(selection_rect(origin_x, origin_y, x, y));
                None
            }
            PointerEvent::Up { x, y } => {
                let (origin_x, origin_y) = active.drag_origin?;
                match selection_rect(origin_x, origin_y, x, y) {
                    Some(rect) => self.terminate(SelectionOutcome::Selected(rect)),
                    None => {
                        self.terminate(SelectionOutcome::Failed(SelectionFailure::EmptySelection))
                    }
                }
            }
            PointerEvent::RightDown { .. } => None,
            PointerEvent::RightUp { .. } => self.terminate(SelectionOutcome::Cancelled),
        }
    }

    pub(crate) fn cancel(&mut self, request_id: RequestId) -> Option<SelectionTerminal> {
        (self.active.as_ref()?.request_id == request_id)
            .then(|| self.terminate(SelectionOutcome::Cancelled))?
    }

    pub(crate) fn desktop_disconnected(&mut self) -> Option<SelectionTerminal> {
        self.active.as_ref()?;
        self.terminate(SelectionOutcome::Failed(SelectionFailure::Runtime(
            SELECTION_LAYOUT_CHANGED.into(),
        )))
    }

    pub(crate) fn watchdog_expired(&mut self, request_id: RequestId) -> Option<SelectionTerminal> {
        let active = self.active.as_ref()?;
        if active.request_id != request_id {
            return None;
        }
        let message = if active.started.elapsed() >= Duration::from_secs(SELECTION_MAX_SECONDS) {
            format!("screen selection exceeded the {SELECTION_MAX_SECONDS}-second limit")
        } else {
            format!("screen selection had no pointer activity for {SELECTION_IDLE_SECONDS} seconds")
        };
        self.terminate(SelectionOutcome::Failed(SelectionFailure::Runtime(message)))
    }

    fn terminate(&mut self, outcome: SelectionOutcome) -> Option<SelectionTerminal> {
        let active = self.active.take()?;
        self.environment.disarm_watchdog();
        self.environment.teardown_surfaces();
        let release_error = active
            .capture_mode_active
            .then(|| {
                self.environment
                    .set_capture_mode(active.request_id, false)
                    .err()
            })
            .flatten();
        Some(match (outcome, release_error) {
            (_, Some(error)) => SelectionTerminal::Failed {
                request_id: active.request_id,
                error: SelectionFailure::Runtime(format!(
                    "could not release screen-selection keyboard capture: {error}"
                )),
            },
            (SelectionOutcome::Selected(rect), None) => SelectionTerminal::Selected {
                request_id: active.request_id,
                rect,
                capture: active.capture,
            },
            (SelectionOutcome::Cancelled, None) => SelectionTerminal::Cancelled {
                request_id: active.request_id,
            },
            (SelectionOutcome::Failed(error), None) => SelectionTerminal::Failed {
                request_id: active.request_id,
                error,
            },
        })
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.active.is_some()
    }

    #[cfg(test)]
    fn environment(&self) -> &E {
        &self.environment
    }
}

enum SelectionOutcome {
    Selected(PhysicalRect),
    Cancelled,
    Failed(SelectionFailure),
}

fn selection_rect(start_x: i32, start_y: i32, end_x: i32, end_y: i32) -> Option<PhysicalRect> {
    let left = start_x.min(end_x);
    let top = start_y.min(end_y);
    let width = (i64::from(start_x) - i64::from(end_x)).unsigned_abs();
    let height = (i64::from(start_y) - i64::from(end_y)).unsigned_abs();
    if width == 0 || height == 0 {
        return None;
    }
    Some(PhysicalRect {
        x: left,
        y: top,
        width: width as u32,
        height: height as u32,
    })
}

pub(crate) type DesktopScreenSelectionCoordinator =
    ScreenSelectionCoordinator<DesktopSelectionEnvironment>;

pub(crate) struct DesktopSelectionEnvironment {
    workers: Rc<Workers>,
    surfaces: Option<ScreenSelectionSurfaces>,
    pointer_monitor: Option<RegionSelectionMonitor>,
    watchdog: Timer,
    surface_ready_retry: Timer,
    surface_ready_deadline: Option<Instant>,
}

impl DesktopSelectionEnvironment {
    pub(crate) fn new(workers: Rc<Workers>) -> Self {
        let surfaces = match rust_platform_windows::region_selection::attached_monitor_regions()
            .and_then(ScreenSelectionSurfaces::new)
        {
            Ok(surfaces) => Some(surfaces),
            Err(error) => {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation stage=surface_precreate result=failed error={error}"
                ));
                None
            }
        };
        Self {
            workers,
            surfaces,
            pointer_monitor: None,
            watchdog: Timer::default(),
            surface_ready_retry: Timer::default(),
            surface_ready_deadline: None,
        }
    }
}

impl SelectionEnvironment for DesktopSelectionEnvironment {
    #[cfg(test)]
    fn capture(&mut self) -> Result<DesktopCapture, CaptureError> {
        use rust_platform_windows::screen_capture::DesktopCaptureBackend as _;

        rust_platform_windows::screen_capture::WindowsDesktopCaptureBackend::default().capture()
    }

    fn set_capture_mode(&mut self, request_id: RequestId, active: bool) -> Result<(), String> {
        self.workers
            .input
            .send(&InputHostCommand::SetScreenCaptureMode { request_id, active })
            .map_err(|error| error.to_string())
    }

    fn show_surfaces(&mut self, capture: &DesktopCapture) -> Result<SurfacePresentation, String> {
        let current_regions = rust_platform_windows::region_selection::attached_monitor_regions()?;
        if !capture_matches_selection_regions(
            capture.backend(),
            capture.bounds(),
            capture.output_bounds(),
            &current_regions,
        ) {
            return Err(SELECTION_LAYOUT_CHANGED.into());
        }
        let needs_rebuild = self
            .surfaces
            .as_ref()
            .is_none_or(|surfaces| !surfaces.regions_match(&current_regions));
        if needs_rebuild {
            if let Some(surfaces) = self.surfaces.take() {
                surfaces.retire();
            }
            self.surfaces = Some(ScreenSelectionSurfaces::new(current_regions.clone())?);
            rust_app_core::diagnostics::log_line(
                "screen_translation stage=surface_precreate result=recreated_for_desktop_layout",
            );
            self.surface_ready_deadline = Some(Instant::now() + SURFACE_READY_DEADLINE);
        }
        let surfaces = self
            .surfaces
            .as_ref()
            .ok_or_else(|| "screen-selection surfaces are unavailable".to_owned())?;
        let deadline = *self
            .surface_ready_deadline
            .get_or_insert_with(|| Instant::now() + SURFACE_READY_DEADLINE);
        if surfaces.await_ready(deadline)? == SurfacePresentation::Preparing {
            return Ok(SurfacePresentation::Preparing);
        }
        surfaces.verify_regions(&current_regions)?;
        if !capture.captured_gdi_layout_is_current() {
            return Err(SELECTION_LAYOUT_CHANGED.into());
        }
        surfaces.present(capture)?;
        self.surface_ready_deadline = None;
        self.surface_ready_retry.stop();
        self.pointer_monitor = Some(RegionSelectionMonitor::start(|event| {
            dispatch_runtime_event(RuntimeEvent::ScreenSelectionPointer(event));
        })?);
        Ok(SurfacePresentation::Ready)
    }

    fn schedule_surface_retry(&mut self, request_id: RequestId) {
        self.surface_ready_retry
            .start(TimerMode::SingleShot, SURFACE_READY_RETRY, move || {
                dispatch_runtime_event(RuntimeEvent::ScreenSelectionSurfacesReady { request_id });
            });
    }

    fn update_selection(&mut self, selection: Option<PhysicalRect>) {
        if let Some(surfaces) = &self.surfaces {
            surfaces.update_selection(selection);
        }
    }

    fn teardown_surfaces(&mut self) {
        self.surface_ready_retry.stop();
        self.surface_ready_deadline = None;
        self.pointer_monitor.take();
        if let Some(surfaces) = &self.surfaces {
            surfaces.retire();
        }
    }

    fn arm_watchdog(&mut self, request_id: RequestId, after: Duration) {
        self.watchdog.start(TimerMode::SingleShot, after, move || {
            dispatch_runtime_event(RuntimeEvent::ScreenSelectionWatchdog { request_id });
        });
    }

    fn disarm_watchdog(&mut self) {
        self.watchdog.stop();
    }

    fn desktop_layout_current(&self, capture: &DesktopCapture) -> bool {
        let Ok(current) = rust_platform_windows::region_selection::attached_monitor_regions()
        else {
            return false;
        };
        self.surfaces
            .as_ref()
            .is_some_and(|surfaces| surfaces.regions_match(&current))
            && capture.captured_gdi_layout_is_current()
    }
}

struct ScreenSelectionSurface {
    region: MonitorRegion,
    overlay: Rc<ScreenRegionOverlay>,
    presenter: OverlayPresenter,
    attached: Rc<Cell<bool>>,
    window_handle: Rc<Cell<u64>>,
}

struct ScreenSelectionSurfaces {
    surfaces: Vec<ScreenSelectionSurface>,
}

impl ScreenSelectionSurfaces {
    fn new(regions: Vec<MonitorRegion>) -> Result<Self, String> {
        let mut surfaces = Vec::with_capacity(regions.len());
        for region in regions {
            let overlay = Rc::new(
                ScreenRegionOverlay::new()
                    .map_err(|error| format!("could not create selection overlay: {error}"))?,
            );
            let presenter = OverlayPresenter::install_always_renderable(
                overlay.window(),
                "screen_region_overlay",
                OverlayContract::ClickThrough,
                None,
            )?;
            overlay.set_selection_active(false);
            overlay
                .window()
                .set_position(PhysicalPosition::new(-32_000, -32_000));
            overlay.window().set_size(PhysicalSize::new(1, 1));
            overlay
                .show()
                .map_err(|error| format!("could not precreate selection overlay: {error}"))?;

            let attached = Rc::new(Cell::new(false));
            let window_handle = Rc::new(Cell::new(0));
            precreate_surface(
                &overlay,
                &presenter,
                Rc::clone(&attached),
                Rc::clone(&window_handle),
            );
            surfaces.push(ScreenSelectionSurface {
                region,
                overlay,
                presenter,
                attached,
                window_handle,
            });
        }
        Ok(Self { surfaces })
    }

    fn verify_regions(&self, current: &[MonitorRegion]) -> Result<(), String> {
        if !self.regions_match(current) {
            return Err("the desktop layout changed after selection surfaces were prepared".into());
        }
        if self.surfaces.iter().any(|surface| !surface.attached.get()) {
            return Err("screen-selection surfaces are still preparing".into());
        }
        Ok(())
    }

    fn await_ready(&self, deadline: Instant) -> Result<SurfacePresentation, String> {
        if self.surfaces.iter().all(|surface| surface.attached.get()) {
            return Ok(SurfacePresentation::Ready);
        }
        if Instant::now() >= deadline {
            return Err("screen-selection surfaces did not attach before the deadline".into());
        }
        Ok(SurfacePresentation::Preparing)
    }

    fn regions_match(&self, current: &[MonitorRegion]) -> bool {
        let prepared = self
            .surfaces
            .iter()
            .map(|surface| surface.region)
            .collect::<Vec<_>>();
        !surface_regions_need_rebuild(&prepared, current)
    }

    fn present(&self, capture: &DesktopCapture) -> Result<(), String> {
        for surface in &self.surfaces {
            if let Err(error) = surface.present(capture) {
                self.retire();
                return Err(error);
            }
        }
        Ok(())
    }

    fn update_selection(&self, selection: Option<PhysicalRect>) {
        for surface in &self.surfaces {
            surface.update_selection(selection);
        }
    }

    fn retire(&self) {
        for surface in &self.surfaces {
            surface.overlay.set_selection_active(false);
            surface
                .presenter
                .retire(surface.overlay.window(), "screen_selection_terminal");
            surface.overlay.set_frozen_image(Image::default());
            surface.overlay.window().set_size(PhysicalSize::new(1, 1));
        }
    }
}

fn surface_regions_need_rebuild(prepared: &[MonitorRegion], current: &[MonitorRegion]) -> bool {
    prepared != current
}

fn capture_matches_selection_regions(
    backend: CaptureBackendKind,
    bounds: PhysicalRect,
    output_bounds: impl Iterator<Item = PhysicalRect>,
    current: &[MonitorRegion],
) -> bool {
    if current.is_empty() {
        return false;
    }
    if backend != CaptureBackendKind::Primary {
        // GDI captures a single virtual rectangle, so the preview for each
        // monitor must fit entirely inside that rectangle.
        return current
            .iter()
            .all(|region| intersect(region.bounds, bounds) == Some(region.bounds));
    }
    let frozen_outputs: Vec<_> = output_bounds.collect();
    // DXGI stores an output per physical monitor rectangle. Compare geometry
    // without depending on enumeration order or duplicate mirrored regions.
    current
        .iter()
        .all(|region| frozen_outputs.contains(&region.bounds))
        && frozen_outputs
            .iter()
            .all(|bounds| current.iter().any(|region| region.bounds == *bounds))
}

impl ScreenSelectionSurface {
    fn present(&self, capture: &DesktopCapture) -> Result<(), String> {
        let ticket = self.presenter.begin_prepare()?;
        let result = (|| {
            let frame = capture
                .crop_for_selection_preview(self.region.bounds)
                .map_err(|error| error.to_string())?;
            if frame.rect != self.region.bounds {
                return Err(SELECTION_LAYOUT_CHANGED.into());
            }
            if frame.stride != frame.rect.width * 4 {
                return Err("screen-selection crop is not tightly packed RGBA".into());
            }
            let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &frame.pixels,
                frame.rect.width,
                frame.rect.height,
            );
            self.overlay.set_frozen_image(Image::from_rgba8(pixels));
            self.overlay.set_selection_active(false);
            self.overlay.window().set_size(PhysicalSize::new(
                self.region.bounds.width,
                self.region.bounds.height,
            ));
            rust_platform_windows::region_selection::place_region_selection_window(
                self.window_handle.get(),
                self.region.bounds,
            )?;
            self.presenter.await_frame(self.overlay.window(), ticket)
        })();
        if let Err(error) = &result {
            self.presenter.abort_prepare(
                self.overlay.window(),
                ticket,
                "screen_selection_present",
                error,
            );
        }
        result
    }

    fn update_selection(&self, selection: Option<PhysicalRect>) {
        let Some(intersection) =
            selection.and_then(|selection| intersect(selection, self.region.bounds))
        else {
            self.overlay.set_selection_active(false);
            self.overlay.window().request_redraw();
            return;
        };
        let scale = self.region.dpi_scale_milli.max(1) as f32 / 1_000.0;
        self.overlay.set_selection_x(
            (i64::from(intersection.x) - i64::from(self.region.bounds.x)) as f32 / scale,
        );
        self.overlay.set_selection_y(
            (i64::from(intersection.y) - i64::from(self.region.bounds.y)) as f32 / scale,
        );
        self.overlay
            .set_selection_width(intersection.width as f32 / scale);
        self.overlay
            .set_selection_height(intersection.height as f32 / scale);
        self.overlay.set_selection_active(true);
        self.overlay.window().request_redraw();
    }
}

fn precreate_surface(
    overlay: &Rc<ScreenRegionOverlay>,
    presenter: &OverlayPresenter,
    attached: Rc<Cell<bool>>,
    window_handle: Rc<Cell<u64>>,
) {
    let weak = overlay.as_weak();
    let presenter = presenter.clone();
    let _ = slint::spawn_local(async move {
        let Some(overlay) = weak.upgrade() else {
            return;
        };
        let result = overlay
            .window()
            .winit_window()
            .await
            .ok()
            .as_deref()
            .and_then(crate::native_window_handle)
            .ok_or_else(|| "native selection-overlay HWND is unavailable".to_owned())
            .and_then(|handle| {
                rust_platform_windows::prepare_transparent_overlay_window(handle)?;
                presenter.attach(handle)?;
                window_handle.set(handle);
                Ok(())
            });
        match result {
            Ok(()) => attached.set(true),
            Err(error) => rust_app_core::diagnostics::log_line(&format!(
                "screen_translation stage=surface_attach result=failed error={error}"
            )),
        }
    });
}

fn intersect(first: PhysicalRect, second: PhysicalRect) -> Option<PhysicalRect> {
    let left = first.x.max(second.x);
    let top = first.y.max(second.y);
    let right = (i64::from(first.x) + i64::from(first.width))
        .min(i64::from(second.x) + i64::from(second.width));
    let bottom = (i64::from(first.y) + i64::from(first.height))
        .min(i64::from(second.y) + i64::from(second.height));
    (right > i64::from(left) && bottom > i64::from(top)).then_some(PhysicalRect {
        x: left,
        y: top,
        width: (right - i64::from(left)) as u32,
        height: (bottom - i64::from(top)) as u32,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rust_platform_windows::region_selection::{MonitorRegion, PointerEvent};
    #[cfg(feature = "screen-translation")]
    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_platform_windows::screen_capture::{
        CaptureBackendKind, CaptureError, CapturedOutput, DesktopCapture, Rotation,
    };
    #[cfg(feature = "screen-translation")]
    use rust_protocol::{
        BlockCompletion, ScreenBlockId, ScreenTextBlock, ScreenTranslationDirection, SourceContext,
        TranslatedScreenBlock, TranslationBackendCapabilities, TranslationLanguage,
    };
    use rust_protocol::{PhysicalRect, RequestId};
    #[cfg(feature = "screen-translation")]
    use std::sync::Arc;

    use super::{
        ScreenSelectionCoordinator, ScreenTranslationBegin, ScreenTranslationCancellation,
        ScreenTranslationCoordinator, ScreenTranslationFlow, SelectionEnvironment,
        SelectionTerminal, SurfacePresentation, surface_regions_need_rebuild,
    };
    #[cfg(feature = "screen-translation")]
    use crate::screen_result::{DocumentError, ScreenTranslationDocument};

    #[cfg(feature = "screen-translation")]
    fn numbered_blocks(texts: impl IntoIterator<Item = String>) -> Vec<ScreenTextBlock> {
        texts
            .into_iter()
            .enumerate()
            .map(|(index, source_text)| ScreenTextBlock {
                block_id: format!("screen-block-{index:04}").into(),
                source_text,
                bounds: rect(0, index as i32 * 10, 50, 10),
                quad: None,
                fragments: Vec::new(),
                fragment_quads: Vec::new(),
                confidence_milli: 900,
                ocr_readings_disagree: false,
            })
            .collect()
    }

    #[test]
    #[cfg(feature = "screen-translation")]
    fn a_dense_capture_keeps_its_text_and_reports_what_does_not_fit() {
        const LIMIT: usize = rust_protocol::MAX_SCREEN_BLOCKS;

        // Within the limit nothing changes, numbers included.
        let mixed = |count: usize| {
            numbered_blocks((0..count).map(|index| {
                if index % 2 == 0 {
                    format!("{index}.5 %")
                } else {
                    format!("Имя {index}")
                }
            }))
        };
        let blocks = mixed(LIMIT);
        let prepared = super::prepare_screen_blocks(blocks.clone());
        assert_eq!((prepared.blocks, prepared.left_out), (blocks, 0));

        // A table fits once its numbers stay in the picture.
        let prepared = super::prepare_screen_blocks(mixed(LIMIT * 2));
        assert_eq!((prepared.blocks.len(), prepared.left_out), (LIMIT, 0));
        assert!(
            prepared
                .blocks
                .iter()
                .all(|block| block.source_text.starts_with("Имя"))
        );
        assert_eq!(prepared.blocks[0].source_text, "Имя 1");

        // Too much text: the first blocks stay, the rest is counted.
        let prepared = super::prepare_screen_blocks(numbered_blocks(
            (0..LIMIT + 7).map(|n| format!("row {n}")),
        ));
        assert_eq!((prepared.blocks.len(), prepared.left_out), (LIMIT, 7));
        assert_eq!(
            prepared.blocks.last().unwrap().source_text,
            format!("row {}", LIMIT - 1)
        );

        // Only numbers: there is still a result to show and copy.
        let prepared =
            super::prepare_screen_blocks(numbered_blocks((0..LIMIT + 7).map(|n| n.to_string())));
        assert_eq!((prepared.blocks.len(), prepared.left_out), (LIMIT, 0));
    }

    #[test]
    #[cfg(feature = "screen-translation")]
    fn a_panic_in_background_work_still_gives_a_result() {
        let result: Result<(), CaptureError> = super::result_or_panic(
            CaptureError::BackendFailure("the capture thread panicked".into()),
            || panic!("expected test panic"),
        );
        assert!(matches!(result, Err(CaptureError::BackendFailure(_))));
        let result: Result<u8, String> = super::result_or_panic("panicked", || Ok(7));
        assert_eq!(result, Ok(7));

        let storage = super::ScreenSnapshotIo::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        storage.submit(|| panic!("expected test panic")).unwrap();
        storage
            .submit(move || sender.send("still running").unwrap())
            .unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(10)),
            Ok("still running")
        );
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> PhysicalRect {
        PhysicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn capture() -> DesktopCapture {
        let output = |bounds: PhysicalRect, color: [u8; 4]| {
            let stride = bounds.width * 4;
            CapturedOutput::try_new(
                bounds,
                Rotation::Identity,
                1_000,
                stride,
                color
                    .into_iter()
                    .cycle()
                    .take(stride as usize * bounds.height as usize)
                    .collect(),
            )
            .unwrap()
        };
        DesktopCapture::try_new(
            1,
            vec![
                output(rect(-1_920, 0, 1_920, 1_080), [1, 2, 3, 255]),
                output(rect(0, 0, 1_920, 1_080), [4, 5, 6, 255]),
            ],
        )
        .unwrap()
    }

    #[cfg(feature = "screen-translation")]
    fn document(request_id: RequestId) -> ScreenTranslationDocument {
        document_with_source(request_id, "Damage 25")
    }

    #[cfg(feature = "screen-translation")]
    fn document_with_source(request_id: RequestId, source: &str) -> ScreenTranslationDocument {
        let frame = Arc::new(
            RgbaFrame::try_new(rect(0, 0, 2, 1), 8, vec![0, 0, 0, 255, 1, 1, 1, 255]).unwrap(),
        );
        ScreenTranslationDocument::new(
            request_id,
            frame,
            vec![
                ScreenTextBlock {
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from("a"),
                    source_text: source.to_owned(),
                    bounds: rect(0, 0, 100, 20),
                    fragments: Vec::new(),
                    confidence_milli: 900,
                    ocr_readings_disagree: false,
                },
                ScreenTextBlock {
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from("b"),
                    source_text: "Cooldown".to_owned(),
                    bounds: rect(0, 20, 100, 20),
                    fragments: Vec::new(),
                    confidence_milli: 900,
                    ocr_readings_disagree: false,
                },
            ],
            SourceContext {
                domain: Some("dota2".to_owned()),
                ..SourceContext::default()
            },
            100,
            200,
        )
        .unwrap()
    }

    #[cfg(feature = "screen-translation")]
    fn translated(id: &str, text: &str) -> TranslatedScreenBlock {
        TranslatedScreenBlock {
            block_id: ScreenBlockId::from(id),
            translated_text: text.to_owned(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }
    }

    #[cfg(feature = "screen-translation")]
    fn failed(id: &str) -> TranslatedScreenBlock {
        TranslatedScreenBlock {
            block_id: ScreenBlockId::from(id),
            translated_text: String::new(),
            completion: BlockCompletion::Failed,
            failure_message: Some("protected_values_changed".into()),
        }
    }

    #[test]
    fn monitor_geometry_or_dpi_change_requires_fresh_selection_surfaces() {
        let prepared = [MonitorRegion {
            bounds: rect(0, 0, 1_920, 1_080),
            dpi_scale_milli: 1_000,
        }];
        assert!(!surface_regions_need_rebuild(&prepared, &prepared));

        let resized = [MonitorRegion {
            bounds: rect(0, 0, 2_560, 1_440),
            dpi_scale_milli: 1_000,
        }];
        assert!(surface_regions_need_rebuild(&prepared, &resized));

        let scaled = [MonitorRegion {
            bounds: prepared[0].bounds,
            dpi_scale_milli: 1_250,
        }];
        assert!(surface_regions_need_rebuild(&prepared, &scaled));
    }

    #[test]
    fn dxgi_requires_the_same_physical_outputs_even_inside_the_old_desktop() {
        let frozen = capture();
        let left = MonitorRegion {
            bounds: rect(-1_920, 0, 1_920, 1_080),
            dpi_scale_milli: 1_000,
        };
        let right = MonitorRegion {
            bounds: rect(0, 0, 1_920, 1_080),
            dpi_scale_milli: 1_500,
        };
        let matches = |regions: &[MonitorRegion]| {
            super::capture_matches_selection_regions(
                CaptureBackendKind::Primary,
                frozen.bounds(),
                frozen.output_bounds(),
                regions,
            )
        };
        assert!(matches(&[right, left]));
        assert!(matches(&[left, right, right]));
        assert!(!matches(&[left]));
        assert!(!matches(&[
            left,
            MonitorRegion {
                bounds: rect(0, 0, 2_560, 1_440),
                ..right
            },
        ]));
        assert!(!matches(&[
            left,
            MonitorRegion {
                bounds: rect(0, 0, 1_600, 900),
                ..right
            },
        ]));
        assert!(!matches(&[
            MonitorRegion {
                bounds: rect(-1_920, 0, 1_600, 1_080),
                ..left
            },
            MonitorRegion {
                bounds: rect(-320, 0, 2_240, 1_080),
                ..right
            },
        ]));

        let span = frozen
            .crop_for_selection_preview(rect(-5, 12, 10, 4))
            .unwrap();
        assert_eq!(span.rect, rect(-5, 12, 10, 4));
        assert_eq!(span.pixel(4, 0), Some([1, 2, 3, 255]));
        assert_eq!(span.pixel(5, 0), Some([4, 5, 6, 255]));
    }

    #[test]
    fn combined_fallback_allows_matching_rectangles_and_rejects_clipped_previews() {
        let captured = rect(-1_920, 0, 3_840, 1_080);
        let left = MonitorRegion {
            bounds: rect(-1_920, 0, 1_920, 1_080),
            dpi_scale_milli: 1_000,
        };
        let right = MonitorRegion {
            bounds: rect(0, 0, 1_920, 1_080),
            dpi_scale_milli: 1_500,
        };
        let matches = |regions: &[MonitorRegion]| {
            super::capture_matches_selection_regions(
                CaptureBackendKind::Fallback,
                captured,
                [captured].into_iter(),
                regions,
            )
        };
        assert!(matches(&[left, right]));
        assert!(!matches(&[
            left,
            MonitorRegion {
                bounds: rect(0, 0, 2_560, 1_440),
                ..right
            },
        ]));
    }

    #[test]
    fn selection_overlay_dims_without_turning_dark_content_black() {
        let source = include_str!("../ui/app.slint");

        assert!(source.contains("in property <float> dim-opacity: 0.28;"));
    }

    struct FakeEnvironment {
        events: Vec<String>,
        capture_result: Result<DesktopCapture, CaptureError>,
        show_error: Option<String>,
        visible_surfaces: usize,
        layout_current: bool,
        surfaces_ready: bool,
        readiness_retries: usize,
    }

    impl FakeEnvironment {
        fn successful() -> Self {
            Self {
                events: Vec::new(),
                capture_result: Ok(capture()),
                show_error: None,
                visible_surfaces: 0,
                layout_current: true,
                surfaces_ready: true,
                readiness_retries: 0,
            }
        }
    }

    impl SelectionEnvironment for FakeEnvironment {
        fn capture(&mut self) -> Result<DesktopCapture, CaptureError> {
            self.events.push("capture".into());
            self.capture_result.clone()
        }

        fn set_capture_mode(&mut self, _request_id: RequestId, active: bool) -> Result<(), String> {
            self.events
                .push(if active { "esc:on" } else { "esc:off" }.into());
            Ok(())
        }

        fn show_surfaces(
            &mut self,
            capture: &DesktopCapture,
        ) -> Result<SurfacePresentation, String> {
            if !self.surfaces_ready {
                self.events.push("surfaces:preparing".into());
                return Ok(SurfacePresentation::Preparing);
            }
            for bounds in capture.output_bounds() {
                self.events.push(format!("show:{}", bounds.x));
                self.visible_surfaces += 1;
            }
            if let Some(error) = self.show_error.take() {
                return Err(error);
            }
            Ok(SurfacePresentation::Ready)
        }

        fn schedule_surface_retry(&mut self, _request_id: RequestId) {
            self.events.push("surfaces:retry".into());
            self.readiness_retries += 1;
        }

        fn update_selection(&mut self, _selection: Option<PhysicalRect>) {}

        fn teardown_surfaces(&mut self) {
            self.events.push("teardown".into());
            self.visible_surfaces = 0;
        }

        fn arm_watchdog(&mut self, _request_id: RequestId, _after: Duration) {}

        fn disarm_watchdog(&mut self) {}

        fn desktop_layout_current(&self, _capture: &DesktopCapture) -> bool {
            self.layout_current
        }
    }

    fn selected_event(terminal: SelectionTerminal) -> String {
        match terminal {
            SelectionTerminal::Selected { rect, .. } => format!(
                "selected:{},{},{},{}",
                rect.x, rect.y, rect.width, rect.height
            ),
            SelectionTerminal::Cancelled { .. } => "cancelled".into(),
            SelectionTerminal::Failed { error, .. } => format!("failed:{error}"),
        }
    }

    #[test]
    fn capture_precedes_escape_capture_and_every_surface() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenSelectionCoordinator::new(FakeEnvironment::successful());

        assert!(coordinator.begin(request_id).is_none());
        assert!(
            coordinator
                .handle_pointer(PointerEvent::Down { x: -10, y: 10 })
                .is_none()
        );
        assert!(
            coordinator
                .handle_pointer(PointerEvent::Move { x: 20, y: 30 })
                .is_none()
        );
        let terminal = coordinator
            .handle_pointer(PointerEvent::Up { x: 20, y: 30 })
            .unwrap();
        let terminal = selected_event(terminal);

        let mut events = coordinator.environment().events.clone();
        events.push(terminal);
        assert_eq!(
            events,
            [
                "capture",
                "show:-1920",
                "show:0",
                "esc:on",
                "teardown",
                "esc:off",
                "selected:-10,10,30,20",
            ]
        );
    }

    #[test]
    fn a_layout_change_during_drag_prevents_submitting_the_frozen_crop() {
        let mut coordinator = ScreenSelectionCoordinator::new(FakeEnvironment::successful());
        assert!(coordinator.begin(RequestId::new()).is_none());
        assert!(
            coordinator
                .handle_pointer(PointerEvent::Down { x: -10, y: 10 })
                .is_none()
        );
        coordinator.environment.layout_current = false;
        assert!(
            coordinator
                .handle_pointer(PointerEvent::Move { x: 20, y: 30 })
                .is_none()
        );

        assert!(matches!(
            coordinator.handle_pointer(PointerEvent::Up { x: 20, y: 30 }),
            Some(SelectionTerminal::Failed {
                error: super::SelectionFailure::Runtime(error),
                ..
            }) if error == super::SELECTION_LAYOUT_CHANGED
        ));
        assert_eq!(coordinator.environment().visible_surfaces, 0);
    }

    #[test]
    fn a_background_capture_can_enter_selection_without_recapturing_on_the_ui_thread() {
        let request_id = RequestId::new();
        let mut environment = FakeEnvironment::successful();
        environment.capture_result = Err(CaptureError::NoOutputs);
        let mut coordinator = ScreenSelectionCoordinator::new(environment);

        assert!(
            coordinator
                .begin_with_capture(request_id, capture())
                .is_none()
        );
        assert_eq!(
            coordinator.environment().events,
            ["show:-1920", "show:0", "esc:on"]
        );
        assert!(coordinator.cancel(request_id).is_some());
    }

    #[test]
    fn rebuilt_surfaces_continue_the_same_request_after_native_attachment() {
        let request_id = RequestId::new();
        let mut environment = FakeEnvironment::successful();
        environment.surfaces_ready = false;
        let mut coordinator = ScreenSelectionCoordinator::new(environment);

        assert!(
            coordinator
                .begin_with_capture(request_id, capture())
                .is_none()
        );
        assert!(coordinator.is_active());
        assert_eq!(
            coordinator.environment().events,
            ["surfaces:preparing", "surfaces:retry"]
        );

        coordinator.environment.surfaces_ready = true;
        assert!(coordinator.surfaces_ready(request_id).is_none());
        assert_eq!(
            coordinator.environment().events,
            [
                "surfaces:preparing",
                "surfaces:retry",
                "show:-1920",
                "show:0",
                "esc:on",
            ]
        );
        assert_eq!(coordinator.environment().readiness_retries, 1);
    }

    #[test]
    fn every_terminal_path_tears_down_once_and_releases_escape_once() {
        let cases = [
            "escape",
            "right",
            "zero",
            "presenter",
            "disconnect",
            "watchdog",
        ];
        for case in cases {
            let request_id = RequestId::new();
            let mut environment = FakeEnvironment::successful();
            if case == "presenter" {
                environment.show_error = Some("renderer unavailable".into());
            }
            let mut coordinator = ScreenSelectionCoordinator::new(environment);
            let begin_terminal = coordinator.begin(request_id);
            if case == "disconnect" {
                coordinator.environment.layout_current = false;
            }
            let terminal = match case {
                "escape" => coordinator.cancel(request_id),
                "right" => {
                    assert!(
                        coordinator
                            .handle_pointer(PointerEvent::RightDown { x: 4, y: 5 })
                            .is_none()
                    );
                    coordinator.handle_pointer(PointerEvent::RightUp { x: 4, y: 5 })
                }
                "zero" => {
                    assert!(
                        coordinator
                            .handle_pointer(PointerEvent::Down { x: 8, y: 9 })
                            .is_none()
                    );
                    coordinator.handle_pointer(PointerEvent::Up { x: 8, y: 9 })
                }
                "presenter" => begin_terminal,
                "disconnect" => coordinator.handle_pointer(PointerEvent::Down { x: 1, y: 1 }),
                "watchdog" => coordinator.watchdog_expired(request_id),
                _ => unreachable!(),
            };

            assert!(terminal.is_some(), "{case} must terminate");
            let captures = coordinator
                .environment()
                .events
                .iter()
                .filter(|event| event.as_str() == "esc:on")
                .count();
            let releases = coordinator
                .environment()
                .events
                .iter()
                .filter(|event| event.as_str() == "esc:off")
                .count();
            assert_eq!(captures, if case == "presenter" { 0 } else { 1 }, "{case}");
            assert_eq!(releases, captures, "{case}");
            assert_eq!(coordinator.environment().visible_surfaces, 0, "{case}");
            assert!(!coordinator.is_active(), "{case}");
        }
    }

    #[test]
    fn the_idle_limit_never_runs_past_the_overall_limit() {
        let now = Instant::now();
        let selection = |started: Instant| super::ActiveSelection {
            request_id: RequestId::new(),
            capture: capture(),
            drag_origin: None,
            capture_mode_active: true,
            started,
            watchdog_armed: started,
        };
        assert_eq!(
            selection(now).watchdog_delay(now),
            Duration::from_secs(super::SELECTION_IDLE_SECONDS)
        );
        let late = now - Duration::from_secs(super::SELECTION_MAX_SECONDS - 5);
        assert_eq!(selection(late).watchdog_delay(now), Duration::from_secs(5));
        let over = now - Duration::from_secs(super::SELECTION_MAX_SECONDS + 5);
        assert_eq!(selection(over).watchdog_delay(now), Duration::ZERO);
    }

    #[test]
    fn stale_escape_and_watchdog_events_do_not_cancel_the_current_request() {
        let request_id = RequestId::new();
        let stale = RequestId::new();
        let mut coordinator = ScreenSelectionCoordinator::new(FakeEnvironment::successful());
        assert!(coordinator.begin(request_id).is_none());

        assert!(coordinator.cancel(stale).is_none());
        assert!(coordinator.watchdog_expired(stale).is_none());
        assert!(coordinator.is_active());
        assert_eq!(
            coordinator
                .environment()
                .events
                .iter()
                .filter(|event| event.as_str() == "esc:off")
                .count(),
            0
        );
    }

    #[test]
    fn newest_screen_request_supersedes_work_and_ignores_stale_ocr() {
        let first = RequestId::new();
        let second = RequestId::new();
        let mut flow = ScreenTranslationFlow::default();

        assert_eq!(flow.begin(first), ScreenTranslationBegin::Started(None));
        assert!(flow.selected(first, rect(10, 20, 300, 120)));
        assert_eq!(
            flow.begin(second),
            ScreenTranslationBegin::Started(Some(ScreenTranslationCancellation::Ocr(first)))
        );
        assert!(flow.selected(second, rect(800, 40, 240, 90)));
        assert_eq!(flow.recognized(first), None);
        assert_eq!(flow.recognized(second), Some(rect(800, 40, 240, 90)));
    }

    #[test]
    fn repeated_hotkey_during_selection_keeps_the_visible_selection_alive() {
        let first = RequestId::new();
        let repeated = RequestId::new();
        let mut flow = ScreenTranslationFlow::default();

        assert_eq!(flow.begin(first), ScreenTranslationBegin::Started(None));
        assert_eq!(
            flow.begin(repeated),
            ScreenTranslationBegin::AlreadySelecting {
                active_request_id: first,
            }
        );
        assert!(flow.is_selecting(first));
        assert!(!flow.is_selecting(repeated));
    }

    #[test]
    fn resource_policy_sees_screen_work_until_completion() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();

        assert!(!coordinator.has_active_work());
        coordinator.begin(request_id);
        assert!(coordinator.has_active_work());
        coordinator.selected(request_id, rect(0, 0, 100, 80));
        assert!(coordinator.has_active_work());
        coordinator.recognized(request_id);
        assert!(coordinator.has_active_work());
        coordinator.complete(request_id);
        assert!(!coordinator.has_active_work());
    }

    #[test]
    fn closing_processing_card_cancels_the_owning_worker() {
        let ocr = RequestId::new();
        let translation = RequestId::new();
        let mut flow = ScreenTranslationFlow::default();

        flow.begin(ocr);
        flow.selected(ocr, rect(0, 0, 100, 80));
        assert_eq!(
            flow.close(ocr),
            Some(ScreenTranslationCancellation::Ocr(ocr))
        );

        flow.begin(translation);
        flow.selected(translation, rect(0, 0, 100, 80));
        flow.recognized(translation);
        assert_eq!(
            flow.close(translation),
            Some(ScreenTranslationCancellation::Translation(translation))
        );
    }

    #[test]
    fn only_completed_content_can_be_pinned_and_flow_owns_no_pixels() {
        let request_id = RequestId::new();
        let mut flow = ScreenTranslationFlow::default();
        flow.begin(request_id);
        flow.selected(request_id, rect(2, 3, 50, 60));
        assert!(!flow.pin_completed(request_id));
        flow.recognized(request_id);
        flow.complete(request_id);
        assert!(flow.pin_completed(request_id));
        assert_eq!(flow.anchor(request_id), None);
        let debug = format!("{flow:?}");
        for pixel_canary in ["rgba", "base64", "pixels", "SECRET_SCREEN_CANARY"] {
            assert!(
                !debug
                    .to_ascii_lowercase()
                    .contains(&pixel_canary.to_ascii_lowercase())
            );
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn canonical_coordinator_projects_blocks_and_preserves_a_user_edit_from_late_machine_work() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        assert_eq!(
            coordinator.begin(request_id),
            ScreenTranslationBegin::Started(None)
        );
        assert!(coordinator.selected(request_id, rect(0, 0, 200, 80)));
        assert_eq!(
            coordinator.recognized(request_id),
            Some(rect(0, 0, 200, 80))
        );
        coordinator.insert_document(document(request_id));

        let (base_revision, blocks, context) = coordinator.translation_input(request_id).unwrap();
        assert_eq!(base_revision, 0);
        assert_eq!(blocks.len(), 2);
        assert_eq!(context.domain.as_deref(), Some("dota2"));
        assert_eq!(
            coordinator
                .apply_partial(
                    request_id,
                    0,
                    ScreenBlockId::from("a"),
                    "Урон 25".to_owned(),
                    None,
                )
                .unwrap(),
            "Урон 25"
        );

        assert_eq!(
            coordinator
                .save_user_edit(
                    request_id,
                    &ScreenBlockId::from("a"),
                    0,
                    "Исправленный урон 25".to_owned(),
                )
                .unwrap(),
            1
        );
        assert!(
            coordinator
                .apply_partial(
                    request_id,
                    0,
                    ScreenBlockId::from("b"),
                    "Поздний фрагмент".to_owned(),
                    None,
                )
                .is_err()
        );
        let projection = coordinator
            .apply_completed(
                request_id,
                0,
                vec![
                    translated("b", "Перезарядка"),
                    translated("a", "Машинный урон 25"),
                ],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        assert_eq!(
            projection.translated_text,
            "Исправленный урон 25\n\nПерезарядка"
        );
        assert_eq!(
            coordinator.copy_text(request_id).unwrap(),
            projection.translated_text
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn first_partial_has_an_image_snapshot_without_finishing_or_committing_the_document() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(request_id);
        coordinator.selected(request_id, rect(0, 0, 2, 1));
        coordinator.recognized(request_id);
        coordinator.insert_document(document(request_id));
        coordinator
            .apply_partial(
                request_id,
                0,
                ScreenBlockId::from("a"),
                "Урон 25".into(),
                None,
            )
            .unwrap();

        let snapshot = coordinator.partial_result_snapshot(request_id).unwrap();
        assert_eq!(snapshot.request_id, request_id);
        assert_eq!(snapshot.revision, 0);
        assert!(snapshot.crop.is_some());
        assert_eq!(snapshot.blocks[0].translation, "Урон 25");
        assert_eq!(snapshot.blocks[0].completion, BlockCompletion::Completed);
        assert_eq!(snapshot.blocks[1].source, "Cooldown");
        assert_eq!(snapshot.blocks[1].translation, "");
        assert_ne!(snapshot.blocks[1].completion, BlockCompletion::Completed);
        assert!(coordinator.has_active_work());
        assert!(!coordinator.can_retry(request_id));
        assert_eq!(
            coordinator.copy_text(request_id),
            Err(DocumentError::IncompleteBlock)
        );

        coordinator
            .apply_completed(
                request_id,
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator.complete(request_id);
        assert!(!coordinator.has_active_work());
        assert_eq!(
            coordinator.copy_text(request_id).unwrap(),
            "Урон 25\n\nПерезарядка"
        );
        assert_eq!(
            coordinator.result_snapshot(request_id).unwrap().0.revision,
            1
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_partial_snapshot_preserves_manual_text_and_rejects_old_generation() {
        let original = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(original));
        coordinator
            .apply_completed(
                original,
                0,
                vec![translated("a", "Урон 25"), failed("b")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator
            .save_user_edit(original, &ScreenBlockId::from("a"), 1, "Мой урон 25".into())
            .unwrap();
        let (retry, _) = coordinator.begin_retry(original, 2, 100).unwrap();
        let base = coordinator.translation_input(retry).unwrap().0;
        assert_eq!(
            coordinator.apply_partial(
                retry,
                base,
                ScreenBlockId::from("a"),
                "Новый урон 25".into(),
                None,
            ),
            Err(DocumentError::UnknownBlockId)
        );
        coordinator
            .apply_partial(
                retry,
                base,
                ScreenBlockId::from("b"),
                "Новая перезарядка".into(),
                None,
            )
            .unwrap();

        let snapshot = coordinator.partial_result_snapshot(retry).unwrap();
        assert_eq!(snapshot.revision, 3);
        assert_eq!(snapshot.blocks[0].translation, "Мой урон 25");
        assert_eq!(snapshot.blocks[1].translation, "Новая перезарядка");
        assert!(coordinator.is_active_work_request(retry));
        assert!(matches!(
            coordinator.partial_result_snapshot(original),
            Err(DocumentError::RequestMismatch)
        ));
        assert_eq!(
            coordinator.apply_partial(
                retry,
                base - 1,
                ScreenBlockId::from("b"),
                "stale".into(),
                None
            ),
            Err(DocumentError::RevisionMismatch)
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn partial_refresh_shows_latest_rows_once_and_ignores_retired_requests() {
        let id = RequestId::new();
        let next = RequestId::new();
        let anchor = rect(0, 0, 200, 80);
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(id);
        assert!(coordinator.selected(id, anchor));
        assert_eq!(coordinator.recognized(id), Some(anchor));
        coordinator.insert_document(document(id));

        coordinator
            .apply_partial(id, 0, "a".into(), "Урон 25".into(), None)
            .unwrap();
        assert!(coordinator.queue_partial_refresh(id));
        coordinator
            .apply_partial(id, 0, "b".into(), "Перезарядка".into(), None)
            .unwrap();
        assert!(!coordinator.queue_partial_refresh(id));
        assert!(coordinator.take_partial_refresh(id));
        let snapshot = coordinator.partial_result_snapshot(id).unwrap();
        assert_eq!(snapshot.blocks[0].translation, "Урон 25");
        assert_eq!(snapshot.blocks[1].translation, "Перезарядка");

        assert!(coordinator.queue_partial_refresh(id));
        coordinator.begin(next);
        assert!(coordinator.selected(next, anchor));
        assert_eq!(coordinator.recognized(next), Some(anchor));
        assert!(coordinator.queue_partial_refresh(next));
        assert!(!coordinator.take_partial_refresh(id));
        assert!(coordinator.take_partial_refresh(next));
        assert!(coordinator.queue_partial_refresh(next));
        assert_eq!(coordinator.complete(next), Some(anchor));
        assert!(!coordinator.take_partial_refresh(next));
        assert!(!coordinator.queue_partial_refresh(next));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn empty_or_unknown_partial_cannot_replace_a_validated_translation() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(request_id));
        coordinator
            .apply_partial(
                request_id,
                0,
                ScreenBlockId::from("a"),
                "Урон 25".into(),
                None,
            )
            .unwrap();
        assert_eq!(
            coordinator.apply_partial(request_id, 0, ScreenBlockId::from("a"), " \n".into(), None),
            Err(DocumentError::IncompleteBlock)
        );
        assert_eq!(
            coordinator.apply_partial(
                request_id,
                0,
                ScreenBlockId::from("unknown"),
                "Неверный".into(),
                None,
            ),
            Err(DocumentError::UnknownBlockId)
        );
        assert_eq!(
            coordinator
                .partial_result_snapshot(request_id)
                .unwrap()
                .blocks[0]
                .translation,
            "Урон 25"
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn view_reflow_uses_current_partials_on_first_capture_and_retry() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(request_id));
        coordinator
            .apply_partial(
                request_id,
                0,
                ScreenBlockId::from("a"),
                "Урон 25".into(),
                None,
            )
            .unwrap();
        assert_eq!(
            coordinator.display_snapshot(request_id).unwrap().blocks[0].translation,
            "Урон 25"
        );
        coordinator
            .apply_completed(
                request_id,
                0,
                vec![translated("a", "Урон 25"), failed("b")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        let (retry, _) = coordinator.begin_retry(request_id, 1, 100).unwrap();
        assert_eq!(
            coordinator.display_snapshot(retry).unwrap().blocks[0].translation,
            "Урон 25"
        );
        coordinator
            .apply_partial(
                retry,
                2,
                ScreenBlockId::from("b"),
                "Новая перезарядка".into(),
                None,
            )
            .unwrap();
        assert_eq!(
            coordinator.display_snapshot(retry).unwrap().blocks[1].translation,
            "Новая перезарядка"
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn partially_failed_completion_keeps_successes_and_the_crop_displayable_without_allowing_copy()
    {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(request_id));
        let projection = coordinator
            .apply_completed(
                request_id,
                0,
                vec![
                    translated("a", "Урон 25"),
                    TranslatedScreenBlock {
                        block_id: ScreenBlockId::from("b"),
                        translated_text: "Cooldown".to_owned(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some("Provider timed out".to_owned()),
                    },
                ],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .expect("partial failure must still expose the completed result");

        assert_eq!(projection.translated_text, "Урон 25");
        assert_eq!(
            coordinator.copy_text(request_id),
            Err(crate::screen_result::DocumentError::IncompleteBlock)
        );
        let (snapshot, source, target) = coordinator.result_snapshot(request_id).unwrap();
        assert!(snapshot.crop.is_some());
        assert_eq!(snapshot.revision, 1);
        assert_eq!(source, TranslationLanguage::English);
        assert_eq!(target, TranslationLanguage::Russian);
        assert_eq!(snapshot.blocks[0].translation, "Урон 25");
        assert_eq!(snapshot.blocks[0].completion, BlockCompletion::Completed);
        assert_eq!(snapshot.blocks[1].source, "Cooldown");
        assert_eq!(snapshot.blocks[1].completion, BlockCompletion::Failed);
        assert_eq!(
            snapshot.blocks[1].failure_message.as_deref(),
            Some("Provider timed out")
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn all_failed_completion_remains_displayable_with_no_translated_copy() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(request_id));
        let projection = coordinator
            .apply_completed(
                request_id,
                0,
                vec![
                    TranslatedScreenBlock {
                        block_id: ScreenBlockId::from("a"),
                        translated_text: "Damage 25".to_owned(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some("Provider timed out".to_owned()),
                    },
                    TranslatedScreenBlock {
                        block_id: ScreenBlockId::from("b"),
                        translated_text: String::new(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some("Provider timed out".to_owned()),
                    },
                ],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .expect("an all-failed result must keep its image and retryable source");

        assert!(projection.translated_text.is_empty());
        assert_eq!(
            coordinator.copy_text(request_id),
            Err(crate::screen_result::DocumentError::IncompleteBlock)
        );
        let (snapshot, _, _) = coordinator.result_snapshot(request_id).unwrap();
        assert!(snapshot.crop.is_some());
        assert_eq!(snapshot.blocks.len(), 2);
        assert_eq!(snapshot.blocks[0].source, "Damage 25");
        assert_eq!(snapshot.blocks[1].source, "Cooldown");
        assert!(snapshot.blocks.iter().all(|block| {
            block.completion == BlockCompletion::Failed && block.failure_message.is_some()
        }));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_preserves_saved_crop_context_and_user_edits_under_a_fresh_request() {
        let original_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(original_id));
        coordinator
            .apply_completed(
                original_id,
                0,
                vec![translated("a", "Урон 25"), failed("b")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator
            .save_user_edit(
                original_id,
                &ScreenBlockId::from("a"),
                1,
                "Мой урон 25".to_owned(),
            )
            .unwrap();
        let (before, _, _) = coordinator.result_snapshot(original_id).unwrap();

        let (retry_id, anchor) = coordinator.begin_retry(original_id, 2, 100).unwrap();

        assert_ne!(retry_id, original_id);
        assert_eq!(anchor, rect(0, 0, 2, 1));
        assert!(coordinator.is_active_work_request(retry_id));
        assert!(!coordinator.is_recognizing(retry_id));
        let (base_revision, blocks, context) = coordinator.translation_input(retry_id).unwrap();
        assert_eq!(base_revision, 3);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].source_text, "Cooldown");
        assert_eq!(context.domain.as_deref(), Some("dota2"));
        let (pending, source, target) = coordinator.result_snapshot(retry_id).unwrap();
        assert!(Arc::ptr_eq(
            before.crop.as_ref().unwrap(),
            pending.crop.as_ref().unwrap()
        ));
        assert_eq!(pending.created_unix_ms, 100);
        assert_eq!(pending.expires_unix_ms, 200);
        assert_eq!(source, TranslationLanguage::English);
        assert_eq!(target, TranslationLanguage::Russian);
        assert_eq!(pending.blocks[0].translation, "Мой урон 25");
        assert_eq!(pending.blocks[1].completion, BlockCompletion::Failed);

        coordinator
            .apply_completed(
                retry_id,
                base_revision,
                vec![translated("b", "Восстановление")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator.complete(retry_id);
        assert_eq!(
            coordinator.copy_text(retry_id).unwrap(),
            "Мой урон 25\n\nВосстановление"
        );

        assert!(!coordinator.can_retry(retry_id));
        assert_eq!(
            coordinator.begin_retry(retry_id, 4, 100),
            Err(DocumentError::RetryUnavailable)
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn route_capabilities_follow_the_accepted_attempt_and_stay_unknown_for_passthrough() {
        let id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(id));
        let structured = TranslationBackendCapabilities::structured();
        let limited = TranslationBackendCapabilities::limited();
        let source = TranslationLanguage::English;
        let target = TranslationLanguage::Russian;
        let mut failed = translated("b", "");
        failed.completion = BlockCompletion::Failed;
        coordinator
            .apply_completed(
                id,
                0,
                vec![translated("a", "Урон 25"), failed],
                source,
                target,
                structured,
            )
            .unwrap();
        let original = coordinator.finished_snapshot(id).unwrap();
        assert_eq!(original.route_capabilities, Some(structured));
        let (retry, _) = coordinator
            .begin_retry(id, original.revision, original.created_unix_ms)
            .unwrap();
        let pending = coordinator.display_snapshot(retry).unwrap();
        assert_eq!(pending.route_capabilities, None);
        assert_eq!(pending.blocks[0].translation, "Урон 25");
        assert!(
            coordinator
                .apply_completed(
                    id,
                    0,
                    vec![translated("b", "Устарело")],
                    source,
                    target,
                    structured
                )
                .is_err()
        );
        assert!(
            coordinator
                .apply_completed(
                    retry,
                    0,
                    vec![translated("b", "Устарело")],
                    source,
                    target,
                    structured
                )
                .is_err()
        );
        coordinator
            .apply_partial(retry, pending.revision, "b".into(), "Ожидание".into(), None)
            .unwrap();
        assert_eq!(
            coordinator
                .partial_result_snapshot(retry)
                .unwrap()
                .route_capabilities,
            None
        );
        coordinator
            .apply_completed(
                retry,
                pending.revision,
                vec![translated("b", "Ожидание")],
                source,
                target,
                limited,
            )
            .unwrap();
        assert_eq!(
            coordinator
                .finished_snapshot(retry)
                .unwrap()
                .route_capabilities,
            Some(limited)
        );

        let copied = RequestId::new();
        coordinator.insert_document(document(copied));
        coordinator
            .apply_completed(
                copied,
                0,
                vec![translated("a", "Damage 25"), translated("b", "Cooldown")],
                source,
                target,
                limited,
            )
            .unwrap();
        assert_eq!(
            coordinator
                .finished_snapshot(copied)
                .unwrap()
                .route_capabilities,
            None
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_ignores_old_completion_partial_and_cancellation_events() {
        let original_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(original_id));
        coordinator
            .apply_completed(
                original_id,
                0,
                vec![translated("a", "Урон 25"), failed("b")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        let (retry_id, _) = coordinator.begin_retry(original_id, 1, 100).unwrap();

        assert!(
            coordinator
                .apply_partial(
                    original_id,
                    0,
                    ScreenBlockId::from("a"),
                    "stale".to_owned(),
                    None
                )
                .is_err()
        );
        assert!(
            coordinator
                .apply_completed(
                    original_id,
                    0,
                    vec![translated("a", "stale"), translated("b", "stale")],
                    TranslationLanguage::English,
                    TranslationLanguage::Russian,
                    TranslationBackendCapabilities::structured(),
                )
                .is_err()
        );
        assert_eq!(coordinator.complete(original_id), None);
        assert_eq!(coordinator.close(original_id), None);
        assert!(coordinator.is_active_work_request(retry_id));
        let (before, _, _) = coordinator.result_snapshot(retry_id).unwrap();
        assert_eq!(before.blocks[0].translation, "Урон 25");
        assert_eq!(before.blocks[1].completion, BlockCompletion::Failed);
        assert_eq!(
            coordinator.apply_partial(
                retry_id,
                0,
                ScreenBlockId::from("a"),
                "stale".to_owned(),
                None
            ),
            Err(crate::screen_result::DocumentError::RevisionMismatch)
        );
        assert!(matches!(
            coordinator.apply_completed(
                retry_id,
                0,
                vec![translated("a", "stale"), translated("b", "stale")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            ),
            Err(crate::screen_result::DocumentError::RevisionMismatch)
        ));
        assert!(coordinator.is_active_work_request(retry_id));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn changing_target_reuses_pixels_and_translates_every_block_in_a_new_result() {
        let id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(id));
        coordinator
            .apply_completed(
                id,
                0,
                vec![translated("a", "Damage 25"), translated("b", "Cooldown")],
                TranslationLanguage::Spanish,
                TranslationLanguage::English,
                TranslationBackendCapabilities::limited(),
            )
            .unwrap();
        let revision = coordinator.finished_snapshot(id).unwrap().revision;
        let revision = coordinator
            .save_user_edit(
                id,
                &ScreenBlockId::from("a"),
                revision,
                "Damage 25 (edited)".into(),
            )
            .unwrap();
        let original = coordinator.finished_snapshot(id).unwrap();
        let requested_target = TranslationLanguage::Russian;
        let (translated_id, anchor) = coordinator
            .begin_language_change(id, revision, Some(requested_target), 150)
            .unwrap();
        assert_ne!(translated_id, id);
        assert_eq!(anchor, original.crop_rect);
        let (_, pending, _) = coordinator.translation_input(translated_id).unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|row| row.block_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        let latest = coordinator.display_snapshot(translated_id).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            original.crop.as_ref().unwrap(),
            latest.crop.as_ref().unwrap()
        ));
        assert_eq!(original.expires_unix_ms, latest.expires_unix_ms);
        assert_ne!(original.capture_id, latest.capture_id);
        assert_eq!(original.blocks[0].translation, "Damage 25 (edited)");
        assert!(latest.blocks.iter().all(|row| row.translation.is_empty()));
        assert_eq!(
            coordinator.requested_target(translated_id),
            Some(requested_target)
        );
        let wrong_direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::Spanish,
            target_language: TranslationLanguage::English,
        };
        assert_eq!(
            coordinator.apply_partial(
                translated_id,
                0,
                "a".into(),
                "Damage 25".into(),
                Some(wrong_direction)
            ),
            Err(DocumentError::DirectionMismatch)
        );
        assert!(matches!(
            coordinator.apply_completed(
                translated_id,
                0,
                vec![translated("a", "Damage 25"), translated("b", "Cooldown")],
                wrong_direction.source_language,
                wrong_direction.target_language,
                TranslationBackendCapabilities::limited()
            ),
            Err(DocumentError::DirectionMismatch)
        ));
        assert_eq!(
            coordinator.apply_partial(
                id,
                0,
                "a".into(),
                "old response".into(),
                Some(wrong_direction)
            ),
            Err(DocumentError::RequestMismatch)
        );
        let direction = ScreenTranslationDirection {
            target_language: requested_target,
            ..wrong_direction
        };
        coordinator
            .apply_partial(
                translated_id,
                0,
                "a".into(),
                "Урон 25".into(),
                Some(direction),
            )
            .unwrap();
        assert_eq!(
            coordinator.language_direction(translated_id),
            Some(direction)
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_rejects_busy_stale_missing_or_expired_requests_without_discarding_the_result() {
        use crate::screen_result::DocumentError;

        for (case, expected_error) in [
            ("busy", DocumentError::TranslationInProgress),
            ("stale", DocumentError::RevisionMismatch),
            ("missing", DocumentError::RequestMismatch),
            ("expired", DocumentError::PixelsExpired),
        ] {
            let original_id = RequestId::new();
            let other_id = RequestId::new();
            let mut coordinator = ScreenTranslationCoordinator::default();
            coordinator.insert_document(document(original_id));
            coordinator
                .apply_completed(
                    original_id,
                    0,
                    vec![translated("a", "Урон 25"), failed("b")],
                    TranslationLanguage::English,
                    TranslationLanguage::Russian,
                    TranslationBackendCapabilities::structured(),
                )
                .unwrap();
            match case {
                "busy" => {
                    coordinator.begin(other_id);
                }
                "expired" => {
                    assert_eq!(
                        coordinator.invalidate_capture_pixels(original_id),
                        (original_id, None)
                    );
                }
                _ => {}
            }
            assert_eq!(
                coordinator.can_retry(if case == "missing" {
                    other_id
                } else {
                    original_id
                }),
                case != "missing" && case != "expired",
                "{case}"
            );

            let outcome = coordinator.begin_retry(
                if case == "missing" {
                    other_id
                } else {
                    original_id
                },
                if case == "stale" { 0 } else { 1 },
                100,
            );

            assert_eq!(outcome, Err(expected_error), "{case}");
            let (retained, _, _) = coordinator.result_snapshot(original_id).unwrap();
            assert_eq!(retained.blocks[0].translation, "Урон 25", "{case}");
            assert_eq!(
                retained.blocks[1].completion,
                BlockCompletion::Failed,
                "{case}"
            );
            assert_eq!(
                coordinator.translation_input(original_id).unwrap().0,
                1,
                "{case}"
            );
            if case == "busy" {
                assert!(coordinator.is_selecting(other_id));
            }
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_rejects_the_retention_deadline_before_cleanup() {
        let capture = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(capture));
        coordinator
            .apply_completed(
                capture,
                0,
                vec![translated("a", "Урон 25"), failed("b")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        let edited = coordinator
            .save_user_edit(capture, &ScreenBlockId::from("a"), 1, "Поправка 25".into())
            .unwrap();
        let before = coordinator.finished_snapshot(capture).unwrap();
        assert!(before.crop.is_some());

        for now in [before.expires_unix_ms, before.expires_unix_ms + 1] {
            assert_eq!(
                coordinator.begin_retry(capture, edited, now),
                Err(DocumentError::PixelsExpired)
            );
            assert!(!coordinator.has_active_work());
            assert_eq!(coordinator.documents.len(), 1);
            let retained = coordinator.finished_snapshot(capture).unwrap();
            assert_eq!(retained.capture_id, capture);
            assert_eq!(retained.revision, edited);
            assert!(retained.crop.is_some());
            assert_eq!(retained.blocks[0].translation, "Поправка 25");
            assert_eq!(retained.blocks[1].completion, BlockCompletion::Failed);
        }

        let (retry, _) = coordinator
            .begin_retry(capture, edited, before.expires_unix_ms - 1)
            .unwrap();
        assert_ne!(retry, capture);
        let (_, blocks, _) = coordinator.translation_input(retry).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, ScreenBlockId::from("b"));

        assert_eq!(
            coordinator.expired_reused_capture(retry, before.expires_unix_ms - 1),
            None
        );
        for now in [before.expires_unix_ms, before.expires_unix_ms + 1] {
            assert_eq!(
                coordinator.expired_reused_capture(retry, now),
                Some(capture)
            );
        }

        let fresh = RequestId::new();
        coordinator.insert_document(document(fresh));
        assert_eq!(
            coordinator.expired_reused_capture(fresh, before.expires_unix_ms),
            None
        );
        assert_eq!(
            coordinator.invalidate_capture_pixels(capture),
            (
                retry,
                Some(ScreenTranslationCancellation::Translation(retry))
            )
        );
        assert!(!coordinator.has_active_work());
        assert!(coordinator.translation_input(retry).is_none());
        assert!(coordinator.translation_input(fresh).is_some());
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn restored_result_cannot_retry_without_the_original_user_edit_provenance() {
        let request_id = RequestId::new();
        let mut restored = document(request_id);
        restored
            .apply_machine_blocks(
                request_id,
                0,
                vec![
                    translated("a", "Ручное исправление 25"),
                    translated("b", "Перезарядка"),
                ],
            )
            .unwrap();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.restore_document(
            restored,
            Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            }),
        );

        assert_eq!(
            coordinator.begin_retry(request_id, 1, 100),
            Err(crate::screen_result::DocumentError::RetryUnavailable)
        );
        assert!(!coordinator.can_retry(request_id));
        assert_eq!(
            coordinator.copy_text(request_id).unwrap(),
            "Ручное исправление 25\n\nПерезарядка"
        );
        assert!(
            coordinator
                .result_snapshot(request_id)
                .unwrap()
                .0
                .crop
                .is_some()
        );
        assert!(!coordinator.has_active_work());
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_of_restored_partial_keeps_accepted_text_and_rejects_overwrite() {
        let id = RequestId::new();
        let mut from_disk = document(id);
        from_disk
            .apply_machine_blocks(
                id,
                0,
                vec![translated("a", "Исправленная строка 25"), failed("b")],
            )
            .unwrap();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.restore_document(
            from_disk,
            Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            }),
        );
        assert!(coordinator.can_retry(id));
        let (retry, _) = coordinator.begin_retry(id, 1, 100).unwrap();
        let (revision, input, _) = coordinator.translation_input(retry).unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].block_id.as_str(), "b");
        let completion = |coordinator: &mut ScreenTranslationCoordinator, rows| {
            coordinator.apply_completed(
                retry,
                revision,
                rows,
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
        };
        assert!(matches!(
            completion(&mut coordinator, vec![]),
            Err(DocumentError::MissingBlockId)
        ));
        assert!(matches!(
            completion(
                &mut coordinator,
                vec![
                    translated("a", "Попытка затереть 25"),
                    translated("b", "Кулдаун")
                ]
            ),
            Err(DocumentError::UnknownBlockId)
        ));
        let result = completion(&mut coordinator, vec![translated("b", "Восстановление")]).unwrap();
        assert_eq!(
            result.translated_text,
            "Исправленная строка 25\n\nВосстановление"
        );
        assert_eq!(
            coordinator.copy_text(retry).unwrap(),
            result.translated_text
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn reopening_a_saved_capture_uses_its_current_live_retry() {
        let id = RequestId::new();
        let mut from_disk = document(id);
        from_disk
            .apply_machine_blocks(id, 0, vec![translated("a", "Урон 25"), failed("b")])
            .unwrap();
        let mut coordinator = ScreenTranslationCoordinator::default();
        let direction = Some(ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        });
        coordinator.restore_document(from_disk.clone(), direction);
        coordinator
            .save_user_edit(id, &ScreenBlockId::from("a"), 1, "Ручная правка 25".into())
            .unwrap();
        let (retry, _) = coordinator.begin_retry(id, 2, 100).unwrap();
        coordinator
            .apply_partial(
                retry,
                3,
                ScreenBlockId::from("b"),
                "Перезарядка".into(),
                None,
            )
            .unwrap();

        assert_eq!(coordinator.restore_document(from_disk, direction), retry);
        assert_eq!(coordinator.request_for_capture(id), Some(retry));
        assert_eq!(coordinator.capture_id(retry), Some(id));
        let snapshot = coordinator.display_snapshot(retry).unwrap();
        assert_eq!(snapshot.blocks[0].translation, "Ручная правка 25");
        assert_eq!(snapshot.blocks[1].translation, "Перезарядка");
        assert!(coordinator.is_active_work_request(retry));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn ocr_only_capture_can_retry_without_inventing_a_language_pair() {
        let id = RequestId::new();
        let mut recovered = document(id);
        recovered.retain_interrupted_translation(None).unwrap();
        let revision = recovered.revision();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.restore_document(recovered, None);
        assert!(coordinator.finished_snapshot(id).unwrap().crop.is_some());
        assert!(matches!(
            coordinator.result_snapshot(id),
            Err(DocumentError::LanguageDirectionUnavailable)
        ));
        assert!(coordinator.can_retry(id));
        let (retry, _) = coordinator.begin_retry(id, revision, 100).unwrap();
        assert!(coordinator.language_direction(retry).is_none());
        let (_, blocks, _) = coordinator.translation_input(retry).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(coordinator.capture_id(retry), Some(id));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_of_a_partial_translation_requires_its_original_language_pair() {
        let id = RequestId::new();
        let mut recovered = document(id);
        recovered
            .apply_machine_blocks(id, 0, vec![translated("a", "Урон 25"), failed("b")])
            .unwrap();
        let revision = recovered.revision();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.restore_document(recovered, None);
        assert!(!coordinator.can_retry(id));
        assert_eq!(
            coordinator.begin_retry(id, revision, 100),
            Err(DocumentError::IncompleteBlock)
        );
        assert_eq!(
            coordinator.display_snapshot(id).unwrap().blocks[0].translation,
            "Урон 25",
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn checkpoint_batches_partial_updates_and_stops_with_its_attempt() {
        let id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(id);
        coordinator.selected(id, rect(0, 0, 2, 1));
        coordinator.recognized(id);
        coordinator.insert_document(document(id));
        let direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };
        coordinator
            .apply_partial(
                id,
                0,
                ScreenBlockId::from("a"),
                "Урон 25".into(),
                Some(direction),
            )
            .unwrap();
        assert_eq!(coordinator.schedule_checkpoint(id), Some(Duration::ZERO));
        assert_eq!(coordinator.schedule_checkpoint(id), None);
        let (first, pair, progress, _) = coordinator.take_checkpoint(id, 150).unwrap();
        assert_eq!(first.blocks[0].translation, "Урон 25");
        assert_eq!(pair, Some(direction));
        assert_eq!(progress, 1);
        assert_eq!(coordinator.schedule_checkpoint(id), None);
        assert_eq!(
            coordinator.apply_partial(
                id,
                0,
                ScreenBlockId::from("a"),
                "Подмена 25".into(),
                Some(direction)
            ),
            Err(DocumentError::ConflictingPartial)
        );

        coordinator
            .apply_partial(
                id,
                0,
                ScreenBlockId::from("b"),
                "Перезарядка".into(),
                Some(direction),
            )
            .unwrap();
        assert_eq!(
            coordinator.schedule_checkpoint(id),
            Some(Duration::from_millis(250))
        );
        coordinator.complete(id);
        assert!(coordinator.take_checkpoint(id, 150).is_none());
        assert_eq!(coordinator.copy_text(id).unwrap(), "Урон 25\n\nПерезарядка");
    }

    #[cfg(feature = "screen-translation")]
    fn hold_snapshot_io(io: &super::ScreenSnapshotIo) -> std::sync::mpsc::Sender<()> {
        let (started, busy) = std::sync::mpsc::channel();
        let (release, hold) = std::sync::mpsc::channel();
        io.submit(move || {
            let _ = started.send(());
            let _ = hold.recv_timeout(Duration::from_secs(10));
        })
        .unwrap();
        busy.recv_timeout(Duration::from_secs(10)).unwrap();
        release
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn provider_failure_keeps_unpaired_numeric_rows_through_archive_and_retry() {
        use crate::screenshot_store::{ScreenshotRetention, ScreenshotStore};

        let path = tempfile::tempdir().unwrap();
        let store =
            Arc::new(ScreenshotStore::open(path.path(), ScreenshotRetention::default()).unwrap());
        let io = super::ScreenSnapshotIo::default();
        let read_latest = || {
            let (send, recv) = std::sync::mpsc::sync_channel(1);
            io.open_latest(Arc::clone(&store), move |result| {
                send.send(result).unwrap();
            })
            .unwrap();
            recv.recv_timeout(Duration::from_secs(60))
                .unwrap()
                .unwrap()
                .unwrap()
        };

        let original_id = RequestId::new();
        let numeric = "+25 35% 002-03";
        let now = crate::unix_ms();
        let mut doc = document_with_source(original_id, numeric);
        doc.created_unix_ms = now;
        doc.expires_unix_ms = now + 60_000;
        let anchor = doc.crop_rect();
        let crop = doc
            .partial_snapshot(&Default::default())
            .unwrap()
            .crop
            .unwrap();
        io.persist_initial(Arc::clone(&store), &doc, crop, None);
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(original_id);
        assert!(coordinator.selected(original_id, anchor));
        assert_eq!(coordinator.recognized(original_id), Some(anchor));
        coordinator.insert_document(doc);
        assert_eq!(coordinator.complete(original_id), Some(anchor));
        let original_revision = coordinator.finished_snapshot(original_id).unwrap().revision;
        let target = Some(TranslationLanguage::Russian);
        let (id, _) = coordinator
            .begin_language_change(original_id, original_revision, target, now + 1)
            .unwrap();
        assert_ne!(id, original_id);
        store.register_capture(id);
        assert!(
            store.load_result(id).unwrap().is_none(),
            "the changed target has no initial archive"
        );
        coordinator
            .apply_partial(id, 0, "b".into(), "Перезарядка".into(), None)
            .unwrap();
        assert_eq!(coordinator.schedule_checkpoint(id), None);
        coordinator
            .apply_partial(id, 0, "a".into(), numeric.into(), None)
            .unwrap();
        assert_eq!(coordinator.schedule_checkpoint(id), Some(Duration::ZERO));
        let checkpoint = coordinator.take_checkpoint(id, now + 1).unwrap();
        assert_eq!(
            (checkpoint.1, checkpoint.2, checkpoint.3),
            (None, 1, target)
        );
        io.persist_checkpoint(Arc::clone(&store), checkpoint);

        let assert_numeric = |snapshot: &crate::screen_result::ScreenResultSnapshot| {
            assert_eq!(snapshot.blocks[0].copyable_translation(), Some(numeric));
            assert_eq!(snapshot.blocks[1].copyable_translation(), None);
        };
        let recovered_checkpoint = read_latest();
        assert_eq!(recovered_checkpoint.document.capture_id(), id);
        assert!(recovered_checkpoint.direction.is_none());
        assert_eq!(recovered_checkpoint.requested_target, target);
        assert_numeric(&recovered_checkpoint.document.result_snapshot().unwrap());

        assert_eq!(coordinator.complete(id), Some(anchor));
        assert!(coordinator.can_retry(id));
        let terminal = coordinator.finished_snapshot(id).unwrap();
        assert_numeric(&terminal);
        io.persist_completed(
            Arc::clone(&store),
            terminal,
            coordinator.language_direction(id),
            coordinator.requested_target(id),
        );

        let saved = read_latest();
        assert!(saved.direction.is_none());
        assert_eq!(saved.requested_target, target);
        let snapshot = saved.document.result_snapshot().unwrap();
        assert_numeric(&snapshot);
        let mut restored = ScreenTranslationCoordinator::default();
        restored.restore_archived_document(saved);
        assert!(restored.can_retry(id));
        let (retry, _) = restored
            .begin_retry(id, snapshot.revision, now + 1)
            .unwrap();
        assert!(restored.language_direction(retry).is_none());
        assert_eq!(restored.requested_target(retry), target);
        let (base, blocks, _) = restored.translation_input(retry).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].source_text, "Cooldown");
        restored
            .apply_completed(
                retry,
                base,
                vec![translated("b", "Перезарядка")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        restored.complete(retry);
        assert_eq!(
            restored.copy_text(retry).unwrap(),
            format!("{numeric}\n\nПерезарядка")
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn open_latest_ignores_deleted_live_captures_before_comparing_age() {
        let mut coordinator = ScreenTranslationCoordinator::default();
        let earlier = RequestId::new();
        let latest = RequestId::new();
        for (id, time) in [(earlier, 100), (latest, 200)] {
            let mut capture = document(id);
            capture.created_unix_ms = time;
            capture.expires_unix_ms = 500;
            coordinator.restore_document(capture, None);
        }
        assert_eq!(
            coordinator.latest_live_capture(300, |id| id == latest),
            Some((earlier, (100, earlier.to_string())))
        );
        assert!(coordinator.latest_live_capture(500, |_| false).is_none());
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn open_latest_observes_the_preceding_ocr_terminal_and_edited_revisions() {
        use crate::screen_result::UserTranslationEdit;
        use crate::screenshot_store::{ScreenshotRetention, ScreenshotStore};

        let dir = tempfile::tempdir().unwrap();
        let store =
            Arc::new(ScreenshotStore::open(dir.path(), ScreenshotRetention::default()).unwrap());
        let io = super::ScreenSnapshotIo::default();
        let release = hold_snapshot_io(&io);
        let (deliver, reads) = std::sync::mpsc::channel();
        let open_latest = || {
            let deliver = deliver.clone();
            io.open_latest(Arc::clone(&store), move |result| {
                let _ = deliver.send(result);
            })
            .unwrap();
        };
        let id = RequestId::new();
        let mut doc = document(id);
        doc.created_unix_ms = crate::unix_ms();
        doc.expires_unix_ms = doc.created_unix_ms + 60_000;
        let crop = doc
            .partial_snapshot(&Default::default())
            .unwrap()
            .crop
            .unwrap();
        io.persist_initial(Arc::clone(&store), &doc, crop, None);
        open_latest();
        let direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };
        doc.apply_machine_blocks(id, 0, vec![translated("a", "Урон 25"), failed("b")])
            .unwrap();
        io.persist_completed(
            Arc::clone(&store),
            doc.result_snapshot().unwrap(),
            Some(direction),
            None,
        );
        open_latest();
        doc.save_user_edit(
            &ScreenBlockId::from("b"),
            doc.revision(),
            UserTranslationEdit::new("Перезарядка"),
        )
        .unwrap();
        io.persist_completed(
            Arc::clone(&store),
            doc.result_snapshot().unwrap(),
            Some(direction),
            None,
        );
        open_latest();

        assert!(store.load_result(id).unwrap().is_none());
        assert!(matches!(
            reads.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        let next_result = || {
            reads
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap()
                .unwrap()
        };
        let ocr = next_result();
        assert_eq!(ocr.document.request_id(), id);
        assert!(ocr.direction.is_none());
        let ocr = ocr.document.result_snapshot().unwrap();
        assert!(
            ocr.blocks
                .iter()
                .all(|block| block.completion == BlockCompletion::Failed)
        );
        let terminal = next_result();
        assert_eq!(terminal.direction, Some(direction));
        let terminal = terminal.document.result_snapshot().unwrap();
        assert_eq!(terminal.revision, 1);
        assert_eq!(terminal.blocks[0].translation, "Урон 25");
        assert_eq!(terminal.blocks[1].completion, BlockCompletion::Failed);
        let edited = next_result().document.result_snapshot().unwrap();
        assert_eq!(edited.revision, 2);
        assert_eq!(edited.blocks[1].translation, "Перезарядка");
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn retry_of_reopened_ocr_only_capture_keeps_its_explicit_target() {
        use crate::screenshot_store::{ScreenshotRetention, ScreenshotStore};

        for target in [None, Some(TranslationLanguage::French)] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(
                ScreenshotStore::open(dir.path(), ScreenshotRetention::default()).unwrap(),
            );
            let io = super::ScreenSnapshotIo::default();
            let capture = RequestId::new();
            let mut document = document(capture);
            document.created_unix_ms = crate::unix_ms();
            document.expires_unix_ms = document.created_unix_ms + 60_000;
            let mut started = ScreenTranslationCoordinator::default();
            started.insert_document(document);
            started.set_requested_target(capture, target);
            let document = &started.documents[&capture];
            let crop = document
                .partial_snapshot(&Default::default())
                .unwrap()
                .crop
                .unwrap();
            io.persist_initial(
                Arc::clone(&store),
                document,
                crop,
                started.requested_target(capture),
            );

            let read_latest = || {
                let (deliver, reads) = std::sync::mpsc::channel();
                io.open_latest(Arc::clone(&store), move |result| {
                    deliver.send(result).unwrap();
                })
                .unwrap();
                reads
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap()
                    .unwrap()
            };
            let assert_restored_retry =
                |stored: crate::screenshot_store::RestoredScreenTranslation| {
                    assert!(
                        stored.direction.is_none(),
                        "OCR alone cannot establish the source language"
                    );
                    let mut reopened = ScreenTranslationCoordinator::default();
                    let restored = reopened.restore_archived_document(stored);
                    assert_eq!(restored, capture);
                    assert!(reopened.can_retry(restored));
                    let revision = reopened.finished_snapshot(restored).unwrap().revision;
                    let (retry, _) = reopened
                        .begin_retry(restored, revision, document.created_unix_ms)
                        .unwrap();
                    assert_ne!(retry, capture);
                    assert!(reopened.language_direction(retry).is_none());
                    let (_, blocks, _) = reopened.translation_input(retry).unwrap();
                    assert_eq!(blocks, document.source_blocks());
                    assert_eq!(
                        reopened.requested_target(retry),
                        target,
                        "retry must keep the captured target"
                    );
                };
            assert_restored_retry(read_latest());
            if target.is_none() {
                let path = dir.path().join(format!("{capture}.json"));
                let mut legacy: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert_eq!(
                    legacy.as_object_mut().unwrap().remove("target_language"),
                    Some(serde_json::Value::Null)
                );
                std::fs::write(path, serde_json::to_vec(&legacy).unwrap()).unwrap();
                assert_restored_retry(read_latest());
            }
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn dismissal_or_replacement_flushes_the_debounced_rows_before_discard() {
        use crate::screenshot_store::{ScreenshotRetention, ScreenshotStore};

        for (replace, deleted) in [(false, false), (true, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(
                ScreenshotStore::open(dir.path(), ScreenshotRetention::default()).unwrap(),
            );
            let id = RequestId::new();
            let next = RequestId::new();
            let now = crate::unix_ms();
            let seed = document(id);
            let mut blocks = seed.source_blocks();
            let mut third = blocks[1].clone();
            third.block_id = ScreenBlockId::from("c");
            third.source_text = "Last row".into();
            blocks.push(third);
            let frame = seed
                .partial_snapshot(&Default::default())
                .unwrap()
                .crop
                .unwrap();
            let document = ScreenTranslationDocument::new(
                id,
                frame,
                blocks,
                SourceContext::default(),
                now,
                now + 60_000,
            )
            .unwrap();
            let mut coordinator = ScreenTranslationCoordinator::default();
            let io = std::rc::Rc::new(super::ScreenSnapshotIo::default());
            let sink_io = std::rc::Rc::clone(&io);
            let sink = Arc::clone(&store);
            coordinator.on_discard_checkpoint(move |checkpoint| {
                sink_io.persist_checkpoint(Arc::clone(&sink), checkpoint);
            });
            coordinator.begin(id);
            coordinator.selected(id, document.crop_rect());
            coordinator.recognized(id);
            coordinator.insert_document(document);
            let direction = ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            };
            coordinator
                .apply_partial(
                    id,
                    0,
                    ScreenBlockId::from("a"),
                    "Урон 25".into(),
                    Some(direction),
                )
                .unwrap();
            assert_eq!(coordinator.schedule_checkpoint(id), Some(Duration::ZERO));
            let (first, _, count, _) = coordinator.take_checkpoint(id, now).unwrap();
            io.persist_checkpoint(
                Arc::clone(&store),
                (first.clone(), Some(direction), count, None),
            );
            let release = hold_snapshot_io(&io);
            let timeout = Duration::from_secs(10);

            coordinator
                .apply_partial(
                    id,
                    0,
                    ScreenBlockId::from("b"),
                    "Перезарядка".into(),
                    Some(direction),
                )
                .unwrap();
            assert_eq!(
                coordinator.schedule_checkpoint(id),
                Some(Duration::from_millis(250))
            );
            if deleted {
                store.delete_now(id).unwrap();
            }
            let cancelled = Some(ScreenTranslationCancellation::Translation(id));
            if replace {
                assert_eq!(
                    coordinator.begin(next),
                    ScreenTranslationBegin::Started(cancelled)
                );
            } else {
                assert_eq!(coordinator.close(id), cancelled);
            }
            assert!(coordinator.take_checkpoint(id, now).is_none());
            assert_eq!(coordinator.close(id), None);
            assert!(matches!(
                coordinator.apply_partial(
                    id,
                    0,
                    ScreenBlockId::from("c"),
                    "Поздний ответ".into(),
                    Some(direction)
                ),
                Err(DocumentError::RequestMismatch)
            ));
            if !deleted {
                let first_only = store.load_result(id).unwrap().unwrap();
                let result = first_only.document.result_snapshot().unwrap();
                assert_eq!(result.blocks[1].completion, BlockCompletion::Failed);
            }
            // A duplicate older write cannot override the closing checkpoint.
            io.persist_checkpoint(Arc::clone(&store), (first, Some(direction), count, None));
            let (deliver, load) = std::sync::mpsc::channel();
            io.open_latest(Arc::clone(&store), move |result| {
                let _ = deliver.send(result);
            })
            .unwrap();
            assert!(matches!(
                load.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            release.send(()).unwrap();
            let restored = load.recv_timeout(timeout).unwrap().unwrap();
            if deleted {
                assert!(restored.is_none());
                continue;
            }
            let restored = restored.unwrap();
            assert_eq!(restored.direction, Some(direction));
            let result = restored.document.result_snapshot().unwrap();
            assert_eq!(result.blocks[0].translation, "Урон 25");
            assert_eq!(result.blocks[1].translation, "Перезарядка");
            assert_eq!(result.blocks[2].completion, BlockCompletion::Failed);
            let retry = restored
                .document
                .retry(RequestId::new(), result.revision, now)
                .unwrap();
            let remaining = retry.machine_input_blocks();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].block_id, ScreenBlockId::from("c"));
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn worker_failure_on_the_first_attempt_keeps_accepted_blocks_and_languages() {
        let request = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(request);
        coordinator.selected(request, rect(0, 0, 2, 1));
        coordinator.recognized(request);
        coordinator.insert_document(document(request));
        let direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };

        let invalid = coordinator.apply_partial(
            request,
            0,
            ScreenBlockId::from("unknown"),
            "Invalid".into(),
            Some(ScreenTranslationDirection {
                target_language: TranslationLanguage::Spanish,
                ..direction
            }),
        );
        assert_eq!(invalid, Err(DocumentError::UnknownBlockId));
        coordinator
            .apply_partial(
                request,
                0,
                ScreenBlockId::from("a"),
                "Урон 25".into(),
                Some(direction),
            )
            .unwrap();
        assert_eq!(
            coordinator.apply_partial(
                request,
                0,
                ScreenBlockId::from("b"),
                "Recarga".into(),
                Some(ScreenTranslationDirection {
                    target_language: TranslationLanguage::Spanish,
                    ..direction
                }),
            ),
            Err(DocumentError::DirectionMismatch),
        );
        coordinator.complete(request);

        let (snapshot, source, target) = coordinator.result_snapshot(request).unwrap();
        assert_eq!(
            (source, target),
            (direction.source_language, direction.target_language)
        );
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.blocks[0].translation, "Урон 25");
        assert_eq!(snapshot.blocks[1].completion, BlockCompletion::Failed);
        let (retry, _) = coordinator
            .begin_retry(request, snapshot.revision, snapshot.created_unix_ms)
            .unwrap();
        let (_, blocks, _) = coordinator.translation_input(retry).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, ScreenBlockId::from("b"));
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn terminating_a_retry_commits_the_successes_already_shown() {
        for received_partial in [false, true] {
            let id = RequestId::new();
            let mut coordinator = ScreenTranslationCoordinator::default();
            coordinator.insert_document(document(id));
            let languages = (TranslationLanguage::English, TranslationLanguage::Russian);
            coordinator
                .apply_completed(
                    id,
                    0,
                    vec![translated("a", "Урон 25"), failed("b")],
                    languages.0,
                    languages.1,
                    TranslationBackendCapabilities::limited(),
                )
                .unwrap();
            let (retry, _) = coordinator.begin_retry(id, 1, 100).unwrap();
            if received_partial {
                coordinator
                    .apply_partial(
                        retry,
                        2,
                        ScreenBlockId::from("b"),
                        "Перезарядка".into(),
                        None,
                    )
                    .unwrap();
            }
            coordinator.complete(retry);

            let current = coordinator.result_snapshot(retry).unwrap().0;
            assert_eq!(current.revision, 3);
            assert_eq!(current.blocks[0].translation, "Урон 25");
            assert_eq!(coordinator.can_retry(retry), !received_partial);
            if received_partial {
                assert_eq!(current.blocks[1].translation, "Перезарядка");
                assert_eq!(current.blocks[1].completion, BlockCompletion::Completed);
                assert_eq!(
                    coordinator.copy_text(retry).unwrap(),
                    "Урон 25\n\nПерезарядка"
                );
            } else {
                assert_eq!(current.blocks[1].completion, BlockCompletion::Failed);
                assert_eq!(
                    current.blocks[1].failure_message.as_deref(),
                    Some("protected_values_changed")
                );
            }
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn invalidated_retry_rejects_late_rows_and_keeps_other_completed_text() {
        let capture = RequestId::new();
        let other = RequestId::new();
        let pair = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };
        for timer_already_released_pixels in [false, true] {
            let mut coordinator = ScreenTranslationCoordinator::default();
            let mut original = document(capture);
            let expires = crate::unix_ms() + 60_000;
            original.expires_unix_ms = expires;
            original
                .apply_machine_blocks(capture, 0, vec![translated("a", "Урон 25"), failed("b")])
                .unwrap();
            coordinator.restore_document(original, Some(pair));
            let mut completed = document(other);
            completed.expires_unix_ms = expires + 60_000;
            completed
                .apply_machine_blocks(
                    other,
                    0,
                    vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
                )
                .unwrap();
            coordinator.restore_document(completed, Some(pair));
            let (retry, _) = coordinator.begin_retry(capture, 1, expires - 1).unwrap();
            coordinator
                .apply_partial(retry, 2, "b".into(), "Перезарядка".into(), Some(pair))
                .unwrap();
            assert!(coordinator.queue_partial_refresh(retry));
            assert!(coordinator.schedule_checkpoint(retry).is_some());
            coordinator
                .on_discard_checkpoint(|_| panic!("invalidated capture produced a checkpoint"));
            let invalidated_id = if timer_already_released_pixels {
                assert_eq!(coordinator.expire_pixels(expires), vec![retry]);
                retry
            } else {
                capture
            };

            assert_eq!(
                coordinator.invalidate_capture_pixels(invalidated_id),
                (
                    retry,
                    Some(ScreenTranslationCancellation::Translation(retry))
                )
            );
            assert!(
                coordinator
                    .invalidate_capture_pixels(invalidated_id)
                    .1
                    .is_none()
            );
            assert!(!coordinator.is_active_work_request(retry));
            assert!(!coordinator.take_partial_refresh(retry));
            assert!(coordinator.take_checkpoint(retry, expires - 1).is_none());
            assert_eq!(
                coordinator.apply_partial(retry, 2, "b".into(), "Поздний ответ".into(), Some(pair)),
                Err(DocumentError::RequestMismatch)
            );
            assert!(matches!(
                coordinator.apply_completed(
                    retry,
                    2,
                    vec![translated("b", "Поздний ответ")],
                    pair.source_language,
                    pair.target_language,
                    TranslationBackendCapabilities::limited(),
                ),
                Err(DocumentError::RequestMismatch)
            ));
            assert!(coordinator.display_snapshot(retry).is_err());
            assert!(coordinator.finished_snapshot(other).unwrap().crop.is_some());
            assert_eq!(coordinator.invalidate_capture_pixels(other), (other, None));
            assert!(coordinator.finished_snapshot(other).unwrap().crop.is_none());
            assert_eq!(
                coordinator.copy_text(other).unwrap(),
                "Урон 25\n\nПерезарядка"
            );
        }
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn invalidating_original_capture_leaves_new_language_attempt_active() {
        let original = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        let mut source = document(original);
        source
            .apply_machine_blocks(original, 0, vec![translated("a", "Урон 25"), failed("b")])
            .unwrap();
        coordinator.restore_document(source, None);
        let target = TranslationLanguage::Spanish;
        let (next, _) = coordinator
            .begin_language_change(original, 1, Some(target), 150)
            .unwrap();

        assert_eq!(
            coordinator.invalidate_capture_pixels(original),
            (original, None)
        );
        assert!(coordinator.is_active_work_request(next));
        assert_eq!(coordinator.capture_id(next), Some(next));
        assert!(coordinator.display_snapshot(next).unwrap().crop.is_some());
        coordinator
            .apply_completed(
                next,
                0,
                vec![translated("a", "Daño 25"), translated("b", "Espera")],
                TranslationLanguage::English,
                target,
                TranslationBackendCapabilities::limited(),
            )
            .unwrap();
        assert!(coordinator.complete(next).is_some());
        assert_eq!(coordinator.copy_text(next).unwrap(), "Daño 25\n\nEspera");
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn expiring_pixels_reports_every_document_whose_live_image_was_released() {
        let expired = RequestId::new();
        let retained = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.insert_document(document(expired));

        let frame = Arc::new(RgbaFrame::try_new(rect(0, 0, 1, 1), 4, vec![0, 0, 0, 255]).unwrap());
        coordinator.insert_document(
            ScreenTranslationDocument::new(
                retained,
                frame,
                vec![ScreenTextBlock {
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from("retained"),
                    source_text: "Retained".to_owned(),
                    bounds: rect(0, 0, 1, 1),
                    fragments: Vec::new(),
                    confidence_milli: 900,
                    ocr_readings_disagree: false,
                }],
                SourceContext::default(),
                100,
                500,
            )
            .unwrap(),
        );

        let released = coordinator.expire_pixels(200);

        assert_eq!(released, vec![expired]);
        assert!(!coordinator.document_has_pixels(expired));
        assert!(coordinator.document_has_pixels(retained));
        assert!(coordinator.expire_pixels(200).is_empty());
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn supersede_and_pixel_expiry_release_only_request_owned_buffers() {
        let first = RequestId::new();
        let second = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(first);
        coordinator.selected(first, rect(0, 0, 20, 20));
        let crop = Arc::new(RgbaFrame::try_new(rect(0, 0, 1, 1), 4, vec![0, 0, 0, 255]).unwrap());
        coordinator.store_crop(first, crop);
        assert!(coordinator.has_pending_crop(first));
        assert_eq!(
            coordinator.begin(second),
            ScreenTranslationBegin::Started(Some(ScreenTranslationCancellation::Ocr(first)))
        );
        assert!(!coordinator.has_pending_crop(first));

        coordinator.selected(second, rect(0, 0, 20, 20));
        coordinator.recognized(second);
        coordinator.insert_document(document(second));
        coordinator
            .apply_completed(
                second,
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator.complete(second);
        assert!(coordinator.pin_completed(second));
        assert!(coordinator.document_has_pixels(second));
        coordinator.expire_pixels(200);
        assert!(!coordinator.document_has_pixels(second));
        assert_eq!(
            coordinator.copy_text(second).unwrap(),
            "Урон 25\n\nПерезарядка"
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn closing_a_pinned_completed_result_discards_its_document_and_pixels() {
        let request_id = RequestId::new();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.begin(request_id);
        coordinator.selected(request_id, rect(0, 0, 20, 20));
        coordinator.recognized(request_id);
        coordinator.insert_document(document(request_id));
        coordinator
            .apply_completed(
                request_id,
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator.complete(request_id);
        assert!(coordinator.pin_completed(request_id));
        assert!(coordinator.document_has_pixels(request_id));

        assert_eq!(coordinator.close(request_id), None);
        assert!(!coordinator.document_has_pixels(request_id));
        assert!(coordinator.copy_text(request_id).is_err());
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn restored_result_can_be_pinned_again_without_changing_another_active_request() {
        let restored = RequestId::new();
        let mut restored_doc = document(restored);
        restored_doc
            .apply_machine_blocks(
                restored,
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
            )
            .unwrap();
        let mut coordinator = ScreenTranslationCoordinator::default();
        coordinator.restore_document(
            restored_doc,
            Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            }),
        );
        let active = RequestId::new();
        coordinator.begin(active);
        coordinator.selected(active, rect(0, 0, 20, 20));

        assert!(coordinator.pin_completed(restored));
        assert!(coordinator.pin_completed(restored));
        assert!(coordinator.is_active_work_request(active));
        assert!(coordinator.result_snapshot(restored).is_ok());
        assert!(!coordinator.pin_completed(RequestId::new()));

        // Superseding an unpinned window closes only its document; a retained
        // pinned document remains available until that window itself closes.
        let abandoned = RequestId::new();
        let mut abandoned_doc = document(abandoned);
        abandoned_doc
            .apply_machine_blocks(
                abandoned,
                0,
                vec![translated("a", "Урон"), translated("b", "Перезарядка")],
            )
            .unwrap();
        coordinator.restore_document(
            abandoned_doc,
            Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            }),
        );
        coordinator.close(abandoned);
        assert!(coordinator.result_snapshot(abandoned).is_err());
        assert!(coordinator.result_snapshot(restored).is_ok());
        assert!(coordinator.is_active_work_request(active));
    }

    #[test]
    fn structured_failure_keeps_anchor_until_user_dismisses_it() {
        let request_id = RequestId::new();
        let anchor = rect(-300, 50, 200, 40);
        let mut flow = ScreenTranslationFlow::default();
        flow.begin(request_id);
        flow.selected(request_id, anchor);
        assert_eq!(flow.complete(request_id), Some(anchor));
        assert_eq!(flow.anchor(request_id), Some(anchor));
        assert_eq!(flow.close(request_id), None);
        assert_eq!(flow.anchor(request_id), None);
    }
}
