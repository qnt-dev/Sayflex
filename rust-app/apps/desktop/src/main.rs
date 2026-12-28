#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    env,
    error::Error,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use preview_modes::{
    indicator_presentation_probe_cycles, indicator_preview_slate_surface, indicator_preview_style,
    run_action_palette_preview, run_indicator_presentation_probe, run_indicator_preview,
    run_layout_preview, run_translation_presentation_probe, run_translation_preview,
    translation_presentation_probe_cycles, translation_preview_mode,
};
use providers_view::sync_providers;
use pulse_matrix::PulseMatrixPalette;
#[cfg(feature = "screen-translation")]
use rust_app_core::worker_stream::{JsonWriter, SendError};
use rust_app_core::{
    BeginDisposition, EndDisposition, LayoutCandidate, SessionPhase, SessionRegistry,
    dictation::{CompletionDelivery, HistoryUpdate, plan_completion},
    hotkeys::format_hotkey,
    provider_drafts::ProviderDraftStore,
};
#[cfg(feature = "screen-translation")]
use rust_ocr_engine::reconstruct_text;
#[cfg(feature = "screen-translation")]
use rust_platform_windows::screen_capture::DesktopCaptureBackend as _;
use rust_protocol::{
    BUILD_COMMIT, DictationLanguage, HistoryEntry, HotkeyAction, HotkeyBindings,
    HotkeyConfiguration, HotkeyFailure, HotkeyRejection, InputHostCommand, InputHostEvent,
    ModelSummary, PROTOCOL_VERSION, PhysicalRect, RequestId, RewriteProviderEntry,
    RewriteProviderStatus, SessionId, SpeechOutputMode, SpeechWorkerCommand, SpeechWorkerEvent,
    TargetSnapshot, TextActionIntent, Transcript, TranscriptionProviderEntry,
    TranscriptionProviderStatus, TranslationAttemptReport, TranslationFailureKind,
    TranslationFailureReport, TranslationHistoryEntry, TranslationLanguage,
    TranslationLanguagePolicy, TranslationModelSummary, TranslationProviderEntry,
    TranslationProviderStatus, TranslationResult, TranslationTier, TranslationWorkerCommand,
    TranslationWorkerEvent,
};
#[cfg(feature = "screen-translation")]
use rust_protocol::{
    GlossaryEntryDraft, GlossaryOrigin, OcrFailureKind, OcrLanguagePolicy, OcrWorkerEvent,
    SourceContext,
};
#[cfg(all(feature = "inspect", feature = "screen-translation"))]
use screen_replay::{ReplayPhase, ReplayStep, ScreenReplayProbe};
#[cfg(feature = "screen-translation")]
use screen_result::{
    DocumentError, MIN_ADMITTED_OCR_CONFIDENCE_MILLI, ScreenTranslationDocument,
    screen_blocks_from_ocr,
};
#[cfg(feature = "screen-translation")]
use screen_result_window::{
    ScreenResultWindowRegistry, create_screen_result_window, get_or_create_screen_result_slot,
    pin_screen_result, present_screen_result, retire_screen_result_slot_by_handle,
};
#[cfg(feature = "screen-translation")]
use screen_translation::ScreenTranslationBegin;
use screen_translation::{
    DesktopScreenSelectionCoordinator, DesktopSelectionEnvironment, ScreenSelectionCoordinator,
    ScreenTranslationCancellation, ScreenTranslationCoordinator, SelectionTerminal,
};
#[cfg(feature = "screen-translation")]
use screen_translation::{ScreenSnapshotIo, SelectionFailure};
#[cfg(feature = "screen-translation")]
use screenshot_store::{
    RestoredScreenTranslation, ScreenshotRetention, ScreenshotStore, ScreenshotStoreError,
    save_frame_permanent,
};
use serde::{Deserialize, Serialize};
use settings_document::{
    SavedSettings, apply_first_run_choice, data_root, load_settings, save_first_run_settings,
    save_settings,
};
use settings_view::{
    close_action_palette, effective_hotkey_bindings, precreate_action_windows, prepend_history_row,
    release_selection, set_indicator_status, set_runtime_status, set_status_problem,
    show_layout_chooser, sync_action_settings, sync_history, sync_hotkey_capture_status,
    sync_models, sync_output_mode, sync_translation_models, wire_action_palette, wire_chooser,
    wire_settings, wire_translator, wire_tray,
};
use slint::winit_030::{
    WinitWindowAccessor,
    winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
};
use slint::{
    ComponentHandle, Image, PhysicalPosition, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
};
#[cfg(feature = "screen-translation")]
use source_context::ContextCollector;
#[cfg(feature = "screen-translation")]
use translation_editor::{
    EditorDraftKey, EditorPhase, TranslationEditorState, host_editor_should_close,
};
use translation_view::{
    StableParagraphStream, TranslationPreviewRegistry, TranslationPreviewSlot,
    adaptive_text_panel_height, apply_translation_preview_layout,
    apply_translation_preview_pin_state, configure_slint_translation_resize,
    create_translation_preview_slot, precreate_translation_preview,
    refresh_cloaked_translation_backdrop, retire_translation_preview, set_translation_status,
    update_translation_preview_content, wire_translation_preview,
};
#[cfg(feature = "screen-translation")]
use translator_status::ScreenUnavailableProvider;
use visualizer::{
    BroadcastMicPalette, CircularSpectrumPalette, INDICATOR_FRAME_INTERVAL, IndicatorAnimation,
    RecordingSurface, VisualizerStyle, WritingSlateSurface, new_recording_indicators,
    new_settings_preview,
};
use worker_supervisor::{
    InitialWorkers, SessionEventRouter, StartupSessionGate, WorkerLifecycle, WorkerRecovery,
    Workers, spawn_initial_workers,
};

mod cuda_activation;
mod cuda_setup;
mod dictation_notice;
mod files_view;
mod first_run;
mod flow_sphere;
#[cfg(feature = "screen-translation")]
mod glossary_view;
mod insertion_notice;
mod installer_locale;
mod localization;
mod microphone_notice;
#[cfg(feature = "screen-translation")]
mod ocr_wire;
mod overlay_presenter;
mod preview_modes;
mod providers_view;
mod pulse_matrix;
mod resource_view;
mod rewrite;
mod rewriting_view;
#[cfg(feature = "screen-translation")]
mod screen_geometry;
#[cfg(feature = "screen-translation")]
mod screen_image_export;
#[cfg(feature = "screen-translation")]
mod screen_inpaint;
#[cfg(all(feature = "inspect", feature = "screen-translation"))]
mod screen_replay;
#[cfg(feature = "screen-translation")]
mod screen_result;
#[cfg(feature = "screen-translation")]
mod screen_result_view;
#[cfg(feature = "screen-translation")]
mod screen_result_window;
#[cfg(feature = "screen-translation")]
mod screen_source_warning;
mod screen_translation;
mod screen_translation_preview;
#[cfg(feature = "screen-translation")]
mod screenshot_store;
mod service_limits;
mod settings_document;
mod settings_preview;
mod settings_projection;
mod settings_view;
#[cfg(feature = "screen-translation")]
mod source_context;
mod speech_backend;
mod speech_processing_watchdog;
mod support_action;
#[cfg(feature = "screen-translation")]
mod translation_editor;
mod translation_view;
mod translator_copy;
mod translator_direction;
mod translator_status;
mod updates_view;
#[cfg(test)]
mod visual_gallery;
mod visualizer;
mod wheel_scroll;
mod words_view;
mod worker_supervisor;

#[cfg(feature = "screen-translation")]
use localization::{ScreenTranslationOutcome, screen_translation_outcome_text};
use localization::{UiLocale, UiText, active_locale, render, text};
use overlay_presenter::{OverlayContract, OverlayPresenter};
use speech_backend::{SpeechBackend, SpeechBackendPreference};

slint::include_modules!();

fn state_text(state: &Rc<RefCell<AppState>>, message: UiText) -> &'static str {
    text(active_locale(state.borrow().ui_locale), message)
}

fn state_message(
    state: &Rc<RefCell<AppState>>,
    message: UiText,
    values: &[(&str, &str)],
) -> String {
    render(active_locale(state.borrow().ui_locale), message, values)
}

const DEFAULT_MODEL: &str = "whisper-large-v3-turbo";
const DEFAULT_TRANSLATION_BLUR_RADIUS: u32 = 3;
const MAX_TRANSLATION_BLUR_RADIUS: u32 = 8;
/// Visible and in-memory history depth. The speech worker keeps the same
/// number of entries on disk.
const HISTORY_RETAINED_ROWS: usize = 250;

fn record_translation_history(
    history: &mut Vec<TranslationHistoryEntry>,
    enabled: bool,
    result: &TranslationResult,
    created_unix_ms: u64,
) {
    if !enabled {
        return;
    }
    history.insert(
        0,
        TranslationHistoryEntry {
            result: result.clone(),
            created_unix_ms,
        },
    );
    history.truncate(HISTORY_RETAINED_ROWS);
}

/// The newest microphone frame, held outside the UI event queue.
static LATEST_AUDIO_LEVEL: Mutex<Option<AudioLevelFrame>> = Mutex::new(None);
/// Set while a wake-up for that frame is already queued for the UI thread.
static AUDIO_LEVEL_QUEUED: AtomicBool = AtomicBool::new(false);

struct AudioLevelFrame {
    instance_id: u64,
    session_id: SessionId,
    peak: f32,
    spectrum: Vec<f32>,
}

/// Keeps only the newest microphone frame and asks for at most one wake-up.
///
/// The worker emits about thirty-one frames a second, each carrying
/// thirty-two spectrum bands. Queueing every one of them puts the transcript
/// that ends a dictation behind a backlog of visualizer updates whenever the
/// UI thread stalls, and then replays frames that are already stale. Only the
/// newest frame can still be worth drawing.
fn record_audio_level(frame: AudioLevelFrame) -> Option<RuntimeEvent> {
    let instance_id = frame.instance_id;
    *LATEST_AUDIO_LEVEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(frame);
    (!AUDIO_LEVEL_QUEUED.swap(true, Ordering::AcqRel))
        .then_some(RuntimeEvent::SpeechAudioLevel { instance_id })
}

fn take_audio_level() -> Option<AudioLevelFrame> {
    // Cleared first: a frame that arrives during the take below queues its own
    // wake-up rather than being dropped.
    AUDIO_LEVEL_QUEUED.store(false, Ordering::Release);
    LATEST_AUDIO_LEVEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

enum RuntimeEvent {
    /// A key stayed down, so the selected text could not be replaced.
    ReplacementBlocked {
        request_id: RequestId,
    },
    Input {
        instance_id: u64,
        event: InputHostEvent,
    },
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    ScreenReplayTick,
    Speech {
        instance_id: u64,
        event: SpeechWorkerEvent,
    },
    MediaFileChosen(std::path::PathBuf),
    Update(updates_view::UpdateEvent),
    FileDialog(files_view::DialogResult),
    /// A coalesced microphone frame is waiting in `LATEST_AUDIO_LEVEL`.
    SpeechAudioLevel {
        instance_id: u64,
    },
    Translation {
        instance_id: u64,
        event: TranslationWorkerEvent,
    },
    #[cfg(feature = "screen-translation")]
    Ocr {
        instance_id: u64,
        event: OcrWorkerEvent,
    },
    DismissTranslationPreview(u64),
    TranslationPreviewPinChanged {
        window_handle: u64,
        pinned: bool,
    },
    TranslationPreviewCopyRequested(RequestId),
    ScrollTranslationPreview {
        window_handle: u64,
        delta: i32,
    },
    #[cfg(feature = "screen-translation")]
    ScreenBlockEditRequested {
        window_handle: u64,
        block_index: i32,
    },
    #[cfg(feature = "screen-translation")]
    ScreenViewModeChanged {
        window_handle: u64,
        mode: i32,
    },
    #[cfg(feature = "screen-translation")]
    ScreenResultDpiChanged {
        window_handle: u64,
    },
    #[cfg(feature = "screen-translation")]
    ScreenTargetLanguageRequested {
        window_handle: u64,
        code: String,
    },
    #[cfg(feature = "screen-translation")]
    ScreenCopyTextRequested {
        owner: screen_result_window::ScreenCopyOwner,
        mode: screen_result::ScreenCopyMode,
        text: String,
    },
    #[cfg(feature = "screen-translation")]
    ScreenTranslationRetryRequested {
        window_handle: u64,
    },
    #[cfg(feature = "screen-translation")]
    ScreenPartialRefresh(RequestId),
    #[cfg(feature = "screen-translation")]
    ScreenResultPresented {
        request_id: RequestId,
        presentation: overlay_presenter::PresentationTicket,
        previous_compact: Option<RequestId>,
    },
    #[cfg(feature = "screen-translation")]
    ScreenResultPresentationFailed {
        request_id: RequestId,
        anchor: PhysicalRect,
        error: String,
        presentation: Option<overlay_presenter::PresentationTicket>,
        attachment_attempt: Option<u64>,
    },
    #[cfg(feature = "screen-translation")]
    ScreenSaveFileRequested {
        window_handle: u64,
        kind: screen_image_export::ScreenImageExportKind,
    },
    #[cfg(feature = "screen-translation")]
    ScreenTranslatedImagePrepared {
        request_id: RequestId,
        previous_notice: String,
        result: Result<Option<screen_image_export::TranslatedImage>, String>,
    },
    #[cfg(feature = "screen-translation")]
    ScreenDeleteImageRequested {
        window_handle: u64,
    },
    /// The user chose a file for a PNG, or closed the question.
    #[cfg(feature = "screen-translation")]
    ScreenSaveAnswered {
        request_id: RequestId,
        saving: bool,
        notice: String,
    },
    #[cfg(feature = "screen-translation")]
    StoredScreenshotSaved {
        request_id: RequestId,
        result: Result<Option<screen_image_export::OverlayCoverage>, String>,
    },
    #[cfg(feature = "screen-translation")]
    StoredScreenshotDeleted {
        request_id: RequestId,
        capture_id: RequestId,
        result: Result<(), String>,
    },
    #[cfg(feature = "screen-translation")]
    ScreenEditorAction {
        session_id: RequestId,
        action: ScreenEditorAction,
    },
    #[cfg(feature = "screen-translation")]
    GlossarySearchRequested(String),
    #[cfg(feature = "screen-translation")]
    GlossarySaveRequested {
        entry_id: String,
        source: String,
        translation: String,
    },
    #[cfg(feature = "screen-translation")]
    GlossaryDeleteRequested(String),
    #[cfg(feature = "screen-translation")]
    GlossaryRetryRequested,
    #[cfg(feature = "screen-translation")]
    ScreenshotRetentionChanged(bool),
    #[cfg(feature = "screen-translation")]
    DeleteStoredScreenshots,
    #[cfg(feature = "screen-translation")]
    StoredScreenshotsDeleted(Result<usize, String>),
    #[cfg(feature = "screen-translation")]
    OpenLatestScreenTranslation,
    #[cfg(feature = "screen-translation")]
    LatestScreenTranslationLoaded(Result<Option<RestoredScreenTranslation>, ScreenshotStoreError>),
    #[cfg(feature = "screen-translation")]
    ScreenPixelsExpired {
        request_id: RequestId,
    },
    ConfirmQueuedModelInstall,
    TranslationModelWaitWatchdog,
    ScreenSelectionPointer(rust_platform_windows::region_selection::PointerEvent),
    ScreenSelectionWatchdog {
        request_id: RequestId,
    },
    ScreenSelectionSurfacesReady {
        request_id: RequestId,
    },
    #[cfg(feature = "screen-translation")]
    ScreenCapturePrepared {
        request_id: RequestId,
        /// `None` when the capture took too long and its hold ended early.
        physical_capture: Option<overlay_presenter::PhysicalCapture>,
        result: Result<PreparedScreenCapture, rust_platform_windows::screen_capture::CaptureError>,
    },
    #[cfg(feature = "screen-translation")]
    ScreenCaptureOverdue(RequestId),
    #[cfg(feature = "screen-translation")]
    ScreenOcrPrepared {
        request_id: RequestId,
        rect: PhysicalRect,
        result: Result<PreparedScreenOcr, ScreenTranslationOutcome>,
    },
    #[cfg(feature = "screen-translation")]
    OcrWatchdog {
        request_id: RequestId,
        instance_id: u64,
    },
    SessionEnd(rust_platform_windows::SessionEndEvent),
    SettingsSaveFailed,
    WorkerError {
        kind: WorkerKind,
        instance_id: u64,
        message: String,
    },
    WorkerExited {
        kind: WorkerKind,
        instance_id: u64,
        exit: rust_platform_windows::ProcessExit,
    },
}

#[cfg(feature = "screen-translation")]
struct PreparedScreenOcr {
    language_policy: OcrLanguagePolicy,
    crop: Arc<rust_platform_windows::screen_capture::RgbaFrame>,
}

#[cfg(feature = "screen-translation")]
struct PreparedScreenCapture {
    capture: rust_platform_windows::screen_capture::DesktopCapture,
    inventory: Option<rust_platform_windows::WindowInventory>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WorkerKind {
    Input,
    Speech,
    Translation,
    #[cfg(feature = "screen-translation")]
    Ocr,
}

type UiEventHandler = Box<dyn FnMut(RuntimeEvent)>;

impl RuntimeEvent {
    fn input(instance_id: u64, event: InputHostEvent) -> Self {
        Self::Input { instance_id, event }
    }

    fn translation(instance_id: u64, event: TranslationWorkerEvent) -> Self {
        Self::Translation { instance_id, event }
    }
    fn filter_current_worker(
        self,
        is_current: impl FnOnce(WorkerKind, u64) -> bool,
    ) -> Option<Self> {
        let (kind, instance_id) = match &self {
            Self::Input { instance_id, .. } => (WorkerKind::Input, *instance_id),
            Self::Speech { instance_id, .. } => (WorkerKind::Speech, *instance_id),
            Self::Translation { instance_id, .. } => (WorkerKind::Translation, *instance_id),
            #[cfg(feature = "screen-translation")]
            Self::Ocr { instance_id, .. } => (WorkerKind::Ocr, *instance_id),
            _ => return Some(self),
        };
        if is_current(kind, instance_id) {
            Some(self)
        } else {
            rust_app_core::diagnostics::log_line(&format!(
                "worker kind={kind:?} instance={instance_id} event=stale_ignored"
            ));
            None
        }
    }
}

#[cfg(test)]
#[path = "worker_event_regression_tests.rs"]
mod worker_event_regression_tests;

thread_local! {
    static UI_EVENT_HANDLER: RefCell<Option<UiEventHandler>> = RefCell::new(None);
}

#[derive(Clone)]
struct RuntimeUi {
    settings: slint::Weak<SettingsWindow>,
    recording_overlays: RecordingOverlays,
    chooser: slint::Weak<SelectionChooser>,
    chooser_presenter: OverlayPresenter,
    action_palette: slint::Weak<ActionPalette>,
    action_palette_presenter: OverlayPresenter,
    translation_previews: Rc<RefCell<TranslationPreviewRegistry>>,
    #[cfg(feature = "screen-translation")]
    screen_result_windows: Rc<RefCell<ScreenResultWindowRegistry>>,
    translator: slint::Weak<TranslatorWindow>,
    tray: slint::Weak<AppTray>,
    state: Rc<RefCell<AppState>>,
    workers: Rc<Workers>,
    indicator_animation: Rc<RefCell<IndicatorAnimation>>,
    insertion_notice: Rc<insertion_notice::InsertionNoticeController>,
    microphone_notice: Rc<microphone_notice::MicrophoneNoticeController>,
    dictation_notice: Rc<dictation_notice::DictationNoticeController>,
    rewrite: Rc<rewrite::RewriteController>,
    screen_selection: Rc<RefCell<DesktopScreenSelectionCoordinator>>,
    screen_translation: Rc<RefCell<ScreenTranslationCoordinator>>,
    #[cfg(feature = "screen-translation")]
    active_screen_editor: Rc<RefCell<Option<ActiveScreenEditor>>>,
    #[cfg(feature = "screen-translation")]
    glossary_view: Rc<RefCell<glossary_view::GlossaryViewState>>,
    #[cfg(feature = "screen-translation")]
    screen_capture_backend:
        Arc<rust_platform_windows::screen_capture::WindowsDesktopCaptureBackend>,
    #[cfg(feature = "screen-translation")]
    screenshot_store: Option<Arc<ScreenshotStore>>,
    #[cfg(feature = "screen-translation")]
    screen_snapshot_io: Rc<ScreenSnapshotIo>,
    /// The request that recognized more blocks than one translation takes.
    #[cfg(feature = "screen-translation")]
    dense_captures: RefCell<HashSet<RequestId>>,
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    screen_replay: Option<Rc<RefCell<ScreenReplayProbe>>>,
}

#[cfg(feature = "screen-translation")]
#[derive(Clone)]
enum ScreenEditorAction {
    Commit,
    Confirm,
    Cancel,
    Retry,
    Split {
        cut_fragment: usize,
        confirmed_source: String,
    },
    Merge,
}

#[cfg(feature = "screen-translation")]
struct ActiveScreenEditor {
    state: TranslationEditorState,
    source_language: TranslationLanguage,
    target_language: TranslationLanguage,
    context: SourceContext,
    host_window_handle: u64,
    block_index: i32,
}

/// The recording HUD deliberately owns two native windows. A Winit/DWM
/// surface's alpha mode is chosen when that window is created, so a single
/// HWND must never be recycled between the legacy panel visualizers and the
/// per-pixel-transparent visualizers. Doing so is what made Circular, Flow
/// Sphere and Writing Slate sometimes inherit a dark rectangle.
#[derive(Clone)]
struct RecordingOverlay {
    indicator: Rc<RecordingIndicator>,
    presenter: OverlayPresenter,
    /// Fixed when the HWND is created. Never change a Winit/DWM surface from
    /// panel composition to per-pixel transparency (or back) at runtime.
    transparent: bool,
}

#[derive(Clone)]
struct RecordingOverlays {
    panel: RecordingOverlay,
    transparent: RecordingOverlay,
}

impl RecordingOverlays {
    fn for_style(&self, style: VisualizerStyle) -> Option<&RecordingOverlay> {
        match style.recording_surface() {
            Some(RecordingSurface::Panel) => Some(&self.panel),
            Some(RecordingSurface::Transparent) => Some(&self.transparent),
            None => None,
        }
    }

    fn set_style(&self, style: VisualizerStyle) {
        visualizer::set_recording_style(
            [&self.panel, &self.transparent]
                .map(|overlay| (&*overlay.indicator, overlay.transparent)),
            style,
        );
    }

    fn set_circular_palette(&self, palette: CircularSpectrumPalette) {
        for overlay in [&self.panel, &self.transparent] {
            overlay.indicator.set_circular_palette(palette.index());
        }
    }

    fn set_broadcast_mic_palette(&self, palette: BroadcastMicPalette) {
        for overlay in [&self.panel, &self.transparent] {
            overlay.indicator.set_broadcast_mic_palette(palette.index());
        }
    }

    fn set_writing_slate_surface(&self, surface: WritingSlateSurface) {
        for overlay in [&self.panel, &self.transparent] {
            overlay.indicator.set_writing_slate_surface(surface.index());
        }
    }

    fn retire_all(&self, reason: &str) {
        for overlay in [&self.panel, &self.transparent] {
            overlay.indicator.set_prepared(false);
            overlay.presenter.retire(overlay.indicator.window(), reason);
        }
    }

    fn retire_inactive_surface(&self, style: VisualizerStyle) {
        let inactive = match style.recording_surface() {
            Some(RecordingSurface::Panel) => Some(&self.transparent),
            Some(RecordingSurface::Transparent) => Some(&self.panel),
            None => None,
        };
        if let Some(inactive) = inactive {
            inactive.indicator.set_prepared(false);
            inactive
                .presenter
                .retire(inactive.indicator.window(), "visualizer_surface_switch");
        } else {
            self.retire_all("visualizer_disabled");
        }
    }
}

struct PendingSelection {
    request_id: RequestId,
    target: TargetSnapshot,
    candidates: Vec<LayoutCandidate>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TextActionMode {
    #[default]
    Adaptive,
    AlwaysPalette,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TranslationDelivery {
    #[default]
    Preview,
    Replace,
    Copy,
}

impl TranslationDelivery {
    fn for_selection_result(self, translated_text: &str, protected_values_changed: bool) -> Self {
        // Only InputHost knows whether a native adapter can replace this field.
        // Keep multi-line automatic replacements available in the preview.
        if protected_values_changed
            || (self == Self::Replace
                && translated_text.contains(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}']))
        {
            Self::Preview
        } else {
            self
        }
    }
}

#[derive(Clone)]
struct PendingTextAction {
    request_id: RequestId,
    target: TargetSnapshot,
    text: String,
    request_started_unix_ms: u64,
}

#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "screen-translation"), allow(dead_code))]
enum TranslationOrigin {
    Selection {
        target: TargetSnapshot,
        delivery: TranslationDelivery,
    },
    #[allow(dead_code)] // Kept for older queued preview state during an in-place upgrade.
    ScreenRegion {
        anchor: PhysicalRect,
    },
    Translator,
}

struct PendingTranslation {
    origin: TranslationOrigin,
    source_text: String,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
    started: Instant,
    request_started_unix_ms: u64,
    first_partial_shown: bool,
    stable_paragraphs: Option<StableParagraphStream>,
}

struct QueuedModelTranslation {
    catalog_id: String,
    request_id: RequestId,
    pending: PendingTranslation,
    /// Only a request waiting for an existing local model has this deadline.
    model_wait_deadline: Option<Instant>,
}

#[derive(Clone, Copy)]
pub(crate) enum QueuedModelMatch {
    Request(RequestId),
    Translator,
}

fn take_matching_queued_model_translation(
    queued: &mut Option<QueuedModelTranslation>,
    expected: QueuedModelMatch,
) -> Option<QueuedModelTranslation> {
    let matches = queued.as_ref().is_some_and(|candidate| match expected {
        QueuedModelMatch::Request(request_id) => candidate.request_id == request_id,
        QueuedModelMatch::Translator => {
            matches!(candidate.pending.origin, TranslationOrigin::Translator)
        }
    });
    matches.then(|| queued.take()).flatten()
}

pub(crate) fn discard_matching_queued_model_translation(
    state: &Rc<RefCell<AppState>>,
    expected: QueuedModelMatch,
) -> Option<RequestId> {
    let mut app = state.borrow_mut();
    let queued =
        take_matching_queued_model_translation(&mut app.queued_model_translation, expected)?;
    app.selection_release_gates.remove(&queued.request_id);
    Some(queued.request_id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompactInstallOffer {
    catalog_id: String,
    display_name: String,
    size_bytes: u64,
}

fn take_pending_translation_install_offer(
    install_offer: Option<CompactInstallOffer>,
    pending: &mut Option<PendingTranslation>,
) -> Option<(CompactInstallOffer, PendingTranslation)> {
    let offer = install_offer?;
    let pending_translation = pending.take()?;
    Some((offer, pending_translation))
}

fn required_compact_install(
    failure: &TranslationFailureReport,
    models: &[TranslationModelSummary],
    install_already_queued: bool,
) -> Option<CompactInstallOffer> {
    if install_already_queued || failure.kind != TranslationFailureKind::LocalModelMissing {
        return None;
    }
    let catalog_id = failure.required_catalog_id.as_deref()?;
    models
        .iter()
        .find(|model| {
            model.catalog_id == catalog_id
                && model.tier == TranslationTier::Compact
                && !model.installed
        })
        .map(|model| CompactInstallOffer {
            catalog_id: model.catalog_id.clone(),
            display_name: model.display_name.clone(),
            size_bytes: model.size_bytes,
        })
}

fn pending_translation_command(
    request_id: RequestId,
    pending: &PendingTranslation,
) -> TranslationWorkerCommand {
    TranslationWorkerCommand::Translate {
        request_id,
        text: pending.source_text.clone(),
        source_language: pending.source_language,
        target_language: pending.target_language,
        language_policy: pending.language_policy,
    }
}

fn confirm_queued_model_install(runtime: &RuntimeUi) {
    let Some((catalog_id, request_id, origin, source_text)) = runtime
        .state
        .borrow()
        .queued_model_translation
        .as_ref()
        .filter(|queued| queued.model_wait_deadline.is_none())
        .map(|queued| {
            (
                queued.catalog_id.clone(),
                queued.request_id,
                queued.pending.origin,
                queued.pending.source_text.clone(),
            )
        })
    else {
        return;
    };

    if let Err(error) = runtime
        .workers
        .translation
        .send(&TranslationWorkerCommand::EnsureModel {
            catalog_id: catalog_id.clone(),
        })
    {
        runtime.state.borrow_mut().queued_model_translation = None;
        runtime
            .state
            .borrow_mut()
            .selection_release_gates
            .remove(&request_id);
        let message = state_message(
            &runtime.state,
            UiText::CouldNotStartTranslation,
            &[("error", &error.to_string())],
        );
        match origin {
            TranslationOrigin::Translator => {
                if let Some(translator) = runtime.translator.upgrade() {
                    translator.set_model_offer_visible(false);
                    translator.set_processing(false);
                    translator.set_presentation_state(4);
                    translator.set_notice_headline(message.clone().into());
                    translator.set_notice_detail("".into());
                    translator.set_status_text(message.clone().into());
                }
            }
            TranslationOrigin::Selection { target, .. } => {
                show_selection_translation_preview(
                    request_id,
                    target,
                    &source_text,
                    &message,
                    &runtime.translation_previews,
                    true,
                );
            }
            TranslationOrigin::ScreenRegion { anchor } => {
                show_screen_translation_preview(
                    request_id,
                    anchor,
                    &source_text,
                    &message,
                    &runtime.translation_previews,
                    true,
                );
            }
        }
        set_status_problem(&runtime.settings, &message);
        return;
    }

    let loading = state_text(&runtime.state, UiText::LocalTranslationLoading);
    match origin {
        TranslationOrigin::Translator => {
            if let Some(translator) = runtime.translator.upgrade() {
                settings_view::invalidate_translator_copy(&translator, &runtime.state);
                translator.set_model_offer_visible(false);
                translator.set_model_offer_action("".into());
                translator.set_processing(true);
                translator.set_presentation_state(1);
                translator.set_notice_headline("".into());
                translator.set_notice_detail("".into());
                translator.set_status_text(loading.into());
            }
        }
        TranslationOrigin::Selection {
            target,
            delivery: TranslationDelivery::Preview,
        } => show_selection_translation_preview(
            request_id,
            target,
            &source_text,
            loading,
            &runtime.translation_previews,
            false,
        ),
        TranslationOrigin::Selection { .. } => {}
        TranslationOrigin::ScreenRegion { anchor } => show_screen_translation_preview(
            request_id,
            anchor,
            &source_text,
            loading,
            &runtime.translation_previews,
            false,
        ),
    }
    set_indicator_status(&runtime.settings, loading);
    rust_app_core::diagnostics::log_line(&format!(
        "translation_pipeline request={request_id} stage=installing_required_pack catalog_id={catalog_id} consent=explicit"
    ));
}

struct PendingReplacement {
    request_id: RequestId,
    text: String,
    /// What must still be selected, where the text came from a selection.
    expected: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum SelectionReleaseGate {
    Pending,
    Released,
    Failed(String),
    AwaitingReplacement {
        target: TargetSnapshot,
        text: String,
    },
}

struct SelectionTranslationRequest {
    request_id: RequestId,
    target: TargetSnapshot,
    text: String,
    delivery: TranslationDelivery,
    request_started_unix_ms: u64,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
}

#[cfg(feature = "screen-translation")]
struct ScreenTranslationRequest {
    request_id: RequestId,
    anchor: PhysicalRect,
    request_started_unix_ms: u64,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
}

const TRANSLATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// How long the translation process may stay silent about one text. The local
/// engine allows itself 30 ms more per character of a long text, up to its
/// limit of 32,000 (`translation_operation_timeout`), and ends the request
/// itself. This stays a minute behind it.
fn translation_deadline(text: &str) -> std::time::Duration {
    let extra = text.chars().count().min(32_000).saturating_sub(4_000);
    TRANSLATION_DEADLINE + std::time::Duration::from_millis(30 * extra as u64)
}

const SPEECH_CAPTURE_REPLY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeechCaptureReply {
    Listening,
    Processing,
}

#[derive(Clone, Copy)]
struct SpeechCaptureWait {
    session_id: SessionId,
    expected: SpeechCaptureReply,
    deadline: Instant,
}

struct WaitingForModel<T> {
    request: T,
    deadline: Instant,
}

impl<T> WaitingForModel<T> {
    fn new(request: T, budget: std::time::Duration) -> Self {
        Self {
            request,
            deadline: Instant::now() + budget,
        }
    }
}

#[derive(Clone, Copy)]
enum ModelWaitFailure {
    Timeout(Instant),
    WorkerExit,
}

impl ModelWaitFailure {
    fn matches(self, deadline: Instant) -> bool {
        match self {
            Self::Timeout(now) => now >= deadline,
            Self::WorkerExit => true,
        }
    }

    fn feedback(self) -> (UiText, &'static str) {
        match self {
            Self::Timeout(_) => (UiText::TranslationFailedTryAgain, "ModelWaitTimeout"),
            Self::WorkerExit => (UiText::WorkerUnavailable, "WorkerExit"),
        }
    }
}

struct PendingInsertLast {
    session_id: Option<SessionId>,
    target: TargetSnapshot,
}

enum InsertLastResolution {
    Insert(Transcript),
    Await(SessionId),
    LoadHistory,
    Unavailable(&'static str),
}

struct SpeechInstallFailure {
    catalog_id: String,
    cancelled: bool,
    /// The files are complete, but the model could not be loaded.
    did_not_start: bool,
    message: String,
}

impl SpeechInstallFailure {
    fn status(&self, locale: UiLocale) -> String {
        if self.did_not_start {
            text(locale, UiText::SpeechModelDidNotStart).to_owned()
        } else if self.cancelled {
            text(locale, UiText::InstallCancelled).to_owned()
        } else {
            render(
                locale,
                UiText::TechnicalFailure,
                &[("code", "model_install"), ("message", &self.message)],
            )
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeechInventoryCheck {
    Pending,
    Failed,
}

impl SpeechInventoryCheck {
    fn label(self) -> UiText {
        match self {
            Self::Pending => UiText::CheckingSpeechModelFiles,
            Self::Failed => UiText::SpeechModelFilesUnverified,
        }
    }
}

struct SpeechInstallAttempt {
    catalog_id: String,
    request_id: RequestId,
    cancelling: bool,
}

impl SpeechInstallAttempt {
    fn label(&self) -> UiText {
        if self.cancelling {
            UiText::CancellingSpeechModelInstall
        } else {
            UiText::OverviewSpeechInstalling
        }
    }
}

struct AppState {
    registry: SessionRegistry,
    targets: HashMap<SessionId, TargetSnapshot>,
    transcripts: HashMap<SessionId, Transcript>,
    latest_history_session: Option<SessionId>,
    history: Vec<HistoryEntry>,
    history_loaded: bool,
    models: Vec<ModelSummary>,
    speech_inventory_check: Option<SpeechInventoryCheck>,
    selected_model_id: String,
    speech_loaded_model_id: Option<String>,
    speech_backend_preference: SpeechBackendPreference,
    speech_backend_active: Option<SpeechBackend>,
    output_mode: SpeechOutputMode,
    dictation_language: DictationLanguage,
    fast_release_previews: bool,
    /// Type dictation instead of pasting it through the clipboard.
    avoid_clipboard_insertion: bool,
    /// A short press of the dictation shortcut records until the next press.
    tap_to_record: bool,
    dictation_words: Vec<rust_protocol::DictationWord>,
    filler_cleanup: rust_protocol::FillerCleanup,
    files: files_view::Files,
    check_for_updates: bool,
    updates: updates_view::Updates,
    visualizer_style: VisualizerStyle,
    circular_spectrum_palette: CircularSpectrumPalette,
    broadcast_mic_palette: BroadcastMicPalette,
    flow_sphere_palette: flow_sphere::FlowSpherePalette,
    pulse_matrix_palette: PulseMatrixPalette,
    writing_slate_surface: WritingSlateSurface,
    input_ready: bool,
    /// The chords the user chose. This is what is saved and validated.
    hotkeys: HotkeyBindings,
    /// What Windows actually registered for the last acknowledged request.
    /// A chord another application holds stays chosen in `hotkeys` and is
    /// reported through `hotkey_errors`; it is never written back as the
    /// user's choice.
    registered_hotkeys: HotkeyBindings,
    pending_hotkeys: Option<(RequestId, HotkeyBindings)>,
    hotkey_errors: HashMap<HotkeyAction, HotkeyRejection>,
    input_paused: bool,
    /// The speech process has completed its protocol handshake. This is
    /// deliberately separate from `speech_ready`: a cloud-first route can
    /// record as soon as the process is alive, without waiting for a local
    /// Whisper model that route will never reach.
    speech_worker_ready: bool,
    speech_ready: bool,
    speech_install_attempt: Option<SpeechInstallAttempt>,
    speech_install_failure: Option<SpeechInstallFailure>,
    /// The model that the worker is loading. A failure names none.
    speech_loading_model_id: Option<String>,
    /// A user-requested memory release keeps the installed selection. The
    /// next local dictation may therefore start the worker's lazy reload.
    speech_reload_on_next_use: bool,
    speech_unloading: bool,
    indicator_session: Option<SessionId>,
    /// The dictation whose shortcut gesture the input host still considers
    /// open. It may outlive the recording: see `release_ended_dictation`.
    open_gesture_session: Option<SessionId>,
    speech_capture_wait: Option<SpeechCaptureWait>,
    active_visualizer_style: Option<VisualizerStyle>,
    release_started: HashMap<SessionId, Instant>,
    /// Milliseconds from the release of the keys to the paste. The insertion
    /// itself is finished later, when the clipboard has its contents back.
    inserted_after: HashMap<SessionId, u64>,
    speech_processing_watchdog: speech_processing_watchdog::SpeechProcessingWatchdog,
    pending_insert_last: Option<PendingInsertLast>,
    pending_selection: Option<PendingSelection>,
    translation_models: Vec<TranslationModelSummary>,
    selected_translation_tier: Option<TranslationTier>,
    selected_translation_model_id: Option<String>,
    translation_loaded_model_id: Option<String>,
    translation_compact_pivot_loaded: bool,
    /// The translation process has completed its protocol handshake. Cloud
    /// text providers depend on this, not on whether a local model is warm.
    translation_worker_ready: bool,
    translation_ready: bool,
    translation_reload_on_next_use: bool,
    /// Recovery skipped the automatic load. A local request must select the
    /// model explicitly so any interrupted runtime installation can resume.
    translation_prepare_deferred: bool,
    translation_preparation_download: Option<(u64, String)>,
    translation_unloading: bool,
    translation_enabled: bool,
    layout_enabled: bool,
    translation_keep_warm: bool,
    translation_blur_radius: u32,
    translation_primary_language: TranslationLanguage,
    translation_secondary_language: TranslationLanguage,
    selection_english_to_russian: bool,
    screen_translation_target_language: Option<TranslationLanguage>,
    text_action_mode: TextActionMode,
    translation_delivery: TranslationDelivery,
    history_enabled: bool,
    screenshot_retention_enabled: bool,
    screenshot_retention_hours: u32,
    screenshot_retention_max_bytes: u64,
    ui_locale: UiLocale,
    applied_installer_language_id: Option<String>,
    pending_text_action: Option<PendingTextAction>,
    pending_selection_captures: HashMap<RequestId, u64>,
    selection_release_gates: HashMap<RequestId, SelectionReleaseGate>,
    /// The text on its way into the selection, kept until it has arrived.
    replacement: Option<PendingReplacement>,
    pending_translations: HashMap<RequestId, PendingTranslation>,
    translator_copy: translator_copy::TranslatorCopy,
    translator_direction: translator_direction::TranslatorDirection,
    /// A "Clear history" request waiting for both workers to answer.
    history_clear: Option<HistoryClear>,
    #[cfg(feature = "screen-translation")]
    /// Copy requests sent to the input host, bound to their window and payload.
    screen_copy_requests: HashMap<RequestId, PendingScreenCopy>,
    /// A user request that discovered its exact compact language pack was not
    /// installed. The installer owns the model operation; this keeps the one
    /// original request so it can resume without making the user click twice.
    queued_model_translation: Option<QueuedModelTranslation>,
    queued_selection_translation: Option<WaitingForModel<SelectionTranslationRequest>>,
    #[cfg(feature = "screen-translation")]
    queued_screen_translation: Option<WaitingForModel<ScreenTranslationRequest>>,
    translation_history: Vec<TranslationHistoryEntry>,
    /// Installs in flight, by catalog id. The workers report progress for
    /// exactly as long as a download runs, so an entry here is the same fact
    /// as "this row is downloading" and the two cannot disagree.
    downloads: HashMap<String, settings_projection::Download>,
    removing_models: HashSet<String>,
    // Invariant: an id is in `downloads` only between a progress report and the
    // next thing the worker says about that id. `finish_download` is the only
    // way out, and every terminal event calls it.
    /// The ordered transcription list as the worker reports it, for Settings.
    transcription_providers: Vec<TranscriptionProviderStatus>,
    /// Which warnings about a nearly used up allowance were shown.
    allowance_watch: service_limits::AllowanceWatch,
    /// The same list as configured and persisted, which is what is sent to the
    /// worker and written back to settings.
    transcription_chain: Vec<TranscriptionProviderEntry>,
    /// The translation list, kept apart from the transcription one all the way
    /// down: a key for Azure Translator is not a key for Azure Speech, and
    /// somebody willing to send audio is not thereby willing to send documents.
    translation_providers: Vec<TranslationProviderStatus>,
    translation_chain: Vec<TranslationProviderEntry>,
    /// What rewrites text, apart from the translation list for the same reason.
    rewrite_providers: Vec<RewriteProviderStatus>,
    rewrite_chain: Vec<RewriteProviderEntry>,
    /// The models that a service has named, until SayFlex ends.
    rewrite_models: HashMap<String, Vec<String>>,
    /// The question that is on its way, and the service it was put to.
    rewrite_models_request: Option<(RequestId, String)>,
    /// Key saves that have been sent and not yet answered.
    ///
    /// A successful `send` puts bytes in a pipe; the store is written later, in
    /// another process, and can fail. Until this existed the window closed the
    /// form, threw away what the user had typed, and wrote the second field to
    /// disk on the strength of the pipe having accepted the message.
    pending_credentials: HashMap<RequestId, PendingCredential>,
    /// Unsaved provider text belongs to Rust, not to a repeated Slint row.
    /// Reordering or refreshing provider status may rebuild that row.
    provider_drafts: ProviderDraftStore,
}

/// One key save the window is waiting to hear about.
#[derive(Debug, Clone)]
pub(crate) struct PendingCredential {
    /// Correlation id retained after the map entry is removed by a timeout.
    pub(crate) operation_id: RequestId,
    /// The row it belongs to, prefixed with its list.
    pub(crate) row_id: String,
    /// The chosen language model, kept back for the same reason as `extra`.
    pub(crate) model: Option<String>,
    /// The second field, held here until the key is known to be stored. It is
    /// settings rather than a secret, and writing it before the key landed left
    /// rows configured for a service they had no key for.
    pub(crate) extra: Option<String>,
    /// What to call the service when telling the user how it went.
    pub(crate) display_name: String,
    /// Whether this operation removes the key rather than storing one. A
    /// removal must not take the row's region or endpoint with it.
    pub(crate) forget: bool,
    /// When this was sent. A worker that dies mid-write answers nothing, and a
    /// form that waits forever is a form holding a key nobody will store.
    pub(crate) sent: Instant,
}

impl AppState {
    /// Where the chosen speech model runs, for the interface.
    fn speech_runs_on(&self) -> Option<SpeechBackend> {
        self.speech_backend_active
            .map(|program| speech_backend::backend_of_model(&self.selected_model_id, program))
    }

    fn new(
        selected_model_id: String,
        output_mode: SpeechOutputMode,
        speech_backend_active: SpeechBackend,
        saved_settings: &SavedSettings,
    ) -> Self {
        Self {
            registry: SessionRegistry::default(),
            targets: HashMap::new(),
            transcripts: HashMap::new(),
            latest_history_session: None,
            history: Vec::new(),
            history_loaded: false,
            models: Vec::new(),
            speech_inventory_check: None,
            selected_model_id,
            speech_loaded_model_id: None,
            speech_backend_preference: saved_settings.speech_backend_preference,
            speech_backend_active: Some(speech_backend_active),
            output_mode,
            dictation_language: saved_settings.dictation_language,
            fast_release_previews: saved_settings.fast_release_previews,
            avoid_clipboard_insertion: saved_settings.avoid_clipboard_insertion,
            tap_to_record: saved_settings.tap_to_record,
            dictation_words: saved_settings.dictation_words.clone(),
            filler_cleanup: saved_settings.filler_cleanup,
            files: files_view::Files::default(),
            check_for_updates: saved_settings.check_for_updates,
            updates: updates_view::Updates::default(),
            visualizer_style: saved_settings.visualizer_style,
            circular_spectrum_palette: saved_settings.circular_spectrum_palette,
            broadcast_mic_palette: saved_settings.broadcast_mic_palette,
            flow_sphere_palette: saved_settings.flow_sphere_palette,
            pulse_matrix_palette: saved_settings.pulse_matrix_palette,
            writing_slate_surface: saved_settings.writing_slate_surface,
            input_ready: false,
            hotkeys: saved_settings.hotkeys.clone(),
            registered_hotkeys: saved_settings.hotkeys.clone(),
            pending_hotkeys: None,
            hotkey_errors: HashMap::new(),
            input_paused: false,
            speech_worker_ready: false,
            speech_ready: false,
            speech_install_attempt: None,
            speech_install_failure: None,
            speech_loading_model_id: None,
            speech_reload_on_next_use: false,
            speech_unloading: false,
            indicator_session: None,
            open_gesture_session: None,
            speech_capture_wait: None,
            active_visualizer_style: None,
            release_started: HashMap::new(),
            inserted_after: HashMap::new(),
            speech_processing_watchdog: Default::default(),
            pending_insert_last: None,
            pending_selection: None,
            translation_models: Vec::new(),
            selected_translation_tier: saved_settings.selected_translation_tier,
            selected_translation_model_id: saved_settings.selected_translation_model_id.clone(),
            translation_loaded_model_id: None,
            translation_compact_pivot_loaded: false,
            translation_worker_ready: false,
            translation_ready: false,
            translation_reload_on_next_use: false,
            translation_prepare_deferred: false,
            translation_preparation_download: None,
            translation_unloading: false,
            translation_enabled: saved_settings.translation_enabled,
            layout_enabled: saved_settings.layout_enabled,
            translation_keep_warm: saved_settings.translation_keep_warm,
            translation_blur_radius: saved_settings.translation_blur_radius,
            translation_primary_language: saved_settings.translation_primary_language,
            translation_secondary_language: saved_settings.translation_secondary_language,
            selection_english_to_russian: saved_settings.selection_english_to_russian,
            screen_translation_target_language: saved_settings.screen_translation_target_language,
            text_action_mode: saved_settings.text_action_mode,
            translation_delivery: saved_settings.translation_delivery,
            pending_text_action: None,
            pending_selection_captures: HashMap::new(),
            selection_release_gates: HashMap::new(),
            replacement: None,
            pending_translations: HashMap::new(),
            translator_copy: translator_copy::TranslatorCopy::default(),
            translator_direction: translator_direction::TranslatorDirection::default(),
            history_clear: None,
            #[cfg(feature = "screen-translation")]
            screen_copy_requests: HashMap::new(),
            queued_model_translation: None,
            queued_selection_translation: None,
            #[cfg(feature = "screen-translation")]
            queued_screen_translation: None,
            translation_history: Vec::new(),
            downloads: HashMap::new(),
            removing_models: HashSet::new(),
            transcription_providers: Vec::new(),
            allowance_watch: service_limits::AllowanceWatch::default(),
            transcription_chain: saved_settings.transcription_providers.clone(),
            translation_providers: Vec::new(),
            translation_chain: saved_settings.translation_providers.clone(),
            rewrite_providers: Vec::new(),
            rewrite_chain: rust_app_core::rewrite_services::complete_chain(
                &saved_settings.rewrite_providers,
            ),
            rewrite_models: HashMap::new(),
            rewrite_models_request: None,
            pending_credentials: HashMap::new(),
            provider_drafts: ProviderDraftStore::default(),
            history_enabled: saved_settings.history_enabled,
            screenshot_retention_enabled: saved_settings.screenshot_retention_enabled,
            screenshot_retention_hours: saved_settings.screenshot_retention_hours,
            screenshot_retention_max_bytes: saved_settings.screenshot_retention_max_bytes,
            ui_locale: saved_settings.ui_locale,
            applied_installer_language_id: saved_settings.applied_installer_language_id.clone(),
        }
    }

    /// The provider that gets the next recording. When none can do what is
    /// asked, the worker says why, so the first one stands for all of them.
    ///
    /// A service that rests after an error is still named, though the worker
    /// tries the others first. Nobody reports the end of that rest, and naming
    /// the computer while the next recording goes to the service would be worse.
    fn first_transcription_provider(&self) -> Option<&TranscriptionProviderStatus> {
        self.transcription_providers
            .iter()
            .filter(|status| status.enabled && status.available)
            .min_by_key(|status| (!self.speech_service_serves(&status.id), status.position))
    }

    /// The enabled service that takes over when `id` refuses.
    fn speech_service_beside(&self, id: &str) -> Option<&str> {
        self.transcription_chain
            .iter()
            .filter(|entry| entry.enabled && entry.id != id)
            .map(|entry| entry.id.as_str())
            .find(|other| {
                providers_view::takes_recordings(self, other)
                    && (*other != "local"
                        || self.models.iter().any(|model| {
                            model.catalog_id == self.selected_model_id && model.installed
                        }))
            })
    }

    /// Whether this service can do what a recording asks for now. The worker
    /// passes over one that cannot: `rust_cloud_speech::capabilities`.
    fn speech_service_serves(&self, id: &str) -> bool {
        (self.output_mode == SpeechOutputMode::OriginalLanguage
            || matches!(id, "local" | "groq" | "custom"))
            && (id != "azure" || self.dictation_language.code().is_some())
    }

    fn local_speech_enabled(&self) -> bool {
        self.transcription_chain.is_empty()
            || self
                .transcription_chain
                .iter()
                .any(|entry| entry.id == "local" && entry.enabled)
    }

    /// Whether at least one enabled transcription route can honour
    /// `TranslateToEnglish`.
    ///
    /// This is a property of the whole configured route, not just of the
    /// selected local Whisper model. Groq and OpenAI-compatible endpoints can
    /// translate even when the local model is deliberately disabled; Azure,
    /// Cloudflare and Deepgram only transcribe and are skipped for that
    /// request shape by the worker.
    fn speech_translation_supported(&self) -> bool {
        let local_supports = self
            .models
            .iter()
            .find(|model| model.catalog_id == self.selected_model_id)
            .is_some_and(|model| model.supports_speech_translation);
        if self.transcription_chain.is_empty() {
            return local_supports;
        }
        self.transcription_chain
            .iter()
            .filter(|entry| entry.enabled)
            .any(|entry| match entry.id.as_str() {
                "groq" | "custom" => true,
                "local" => local_supports,
                _ => false,
            })
    }

    /// The service that a rewrite asks first, or `None` when the local model
    /// comes first or nothing can rewrite.
    fn rewrite_service(&self) -> Option<&RewriteProviderEntry> {
        use rust_app_core::rewrite_services::{LOCAL, first_usable};
        let first = first_usable(&self.rewrite_chain, |id| {
            providers_view::has_key(self, providers_view::Kind::Rewrite, id)
        })?;
        Some(&self.rewrite_chain[first]).filter(|entry| entry.id != LOCAL)
    }

    fn local_translation_enabled(&self) -> bool {
        self.translation_chain.is_empty()
            || self
                .translation_chain
                .iter()
                .any(|entry| entry.id == "local" && entry.enabled)
    }

    /// Whether the configured transcription route can accept a recording now.
    /// Cloud-only operation depends on the worker handshake; local operation
    /// additionally depends on a loaded model.
    fn speech_path_ready(&self) -> bool {
        match self.first_transcription_provider() {
            Some(status) if status.id == "local" => self.speech_ready,
            Some(_) => self.speech_worker_ready,
            None => self.transcription_providers.is_empty() && self.speech_ready,
        }
    }

    fn speech_path_can_start(&self) -> bool {
        if self.speech_path_ready() {
            return true;
        }
        self.speech_route_prefers_local()
            && self.speech_worker_ready
            && self.speech_reload_on_next_use
            && !self.speech_unloading
    }

    fn speech_route_prefers_local(&self) -> bool {
        match self.first_transcription_provider() {
            Some(status) => status.id == "local",
            None => self.transcription_providers.is_empty(),
        }
    }

    fn speech_waits_for_local(&self) -> bool {
        self.speech_route_prefers_local() && !self.speech_ready
    }

    fn begin_speech_model_install(&mut self, catalog_id: String, request_id: RequestId) {
        if self.selected_model_id == catalog_id {
            self.speech_install_failure = None;
        }
        self.speech_install_attempt = Some(SpeechInstallAttempt {
            catalog_id,
            request_id,
            cancelling: false,
        });
    }

    fn apply_speech_inventory(&mut self, mut models: Vec<ModelSummary>) {
        // The user can choose another model while an inventory request runs.
        for model in &mut models {
            model.selected = model.catalog_id == self.selected_model_id;
        }
        self.models = models;
        self.speech_inventory_check = None;
    }

    fn speech_install_for(&self, catalog_id: &str) -> Option<&SpeechInstallAttempt> {
        self.speech_install_attempt
            .as_ref()
            .filter(|attempt| attempt.catalog_id == catalog_id)
    }

    fn selected_speech_install_failure(&self) -> Option<&SpeechInstallFailure> {
        self.speech_install_failure.as_ref().filter(|failure| {
            self.local_speech_enabled()
                && self.speech_waits_for_local()
                && failure.catalog_id == self.selected_model_id
        })
    }

    /// Whether replacing the speech process now would lose something.
    fn translation_model_is_downloading(&self) -> bool {
        self.translation_models
            .iter()
            .any(|model| self.downloads.contains_key(&model.catalog_id))
    }

    fn speech_worker_is_in_use(&self) -> bool {
        self.registry.has_pending_work()
            || self.indicator_session.is_some()
            || !self.downloads.is_empty()
            || self.speech_unloading
            || self.files.is_active()
    }

    /// The speech process is gone or was replaced. Nothing it still owed will
    /// arrive: no transcript, no download progress, no answer about a model.
    fn forget_speech_worker(&mut self) {
        self.speech_worker_ready = false;
        self.speech_ready = false;
        self.speech_loaded_model_id = None;
        self.speech_reload_on_next_use = false;
        self.speech_unloading = false;
        self.speech_capture_wait = None;
        self.speech_processing_watchdog = Default::default();
        self.files.worker_lost();
        for model in &self.models {
            self.downloads.remove(&model.catalog_id);
            self.removing_models.remove(&model.catalog_id);
        }
        // Older recordings that have already yielded their indicator to
        // another session cannot be finished either.
        let orphaned: Vec<_> = self
            .release_started
            .keys()
            .copied()
            .filter(|id| self.registry.phase(*id) == Some(SessionPhase::Processing))
            .collect();
        for session_id in orphaned {
            let _ = self.registry.fail(session_id);
            self.targets.remove(&session_id);
            self.release_started.remove(&session_id);
            self.pending_insert_last
                .take_if(|pending| pending.session_id == Some(session_id));
        }
    }

    /// Ends the dictation that owns the overlay, without a transcript.
    fn end_active_dictation(&mut self) -> Option<SessionId> {
        self.active_visualizer_style = None;
        let session_id = self.indicator_session.take()?;
        let _ = self.registry.fail(session_id);
        self.targets.remove(&session_id);
        self.release_started.remove(&session_id);
        Some(session_id)
    }

    fn expect_speech_capture_reply(
        &mut self,
        session_id: SessionId,
        expected: SpeechCaptureReply,
        now: Instant,
    ) {
        // A release can be sent before the microphone acknowledged Begin.
        // Keep the original deadline while waiting for the later reply.
        let deadline = self
            .speech_capture_wait
            .filter(|wait| wait.session_id == session_id)
            .map_or(now + SPEECH_CAPTURE_REPLY_DEADLINE, |wait| wait.deadline);
        self.speech_capture_wait = Some(SpeechCaptureWait {
            session_id,
            expected,
            deadline,
        });
    }

    fn acknowledge_speech_capture_reply(
        &mut self,
        session_id: SessionId,
        reply: SpeechCaptureReply,
    ) {
        let _ = self
            .speech_capture_wait
            .take_if(|wait| wait.session_id == session_id && wait.expected == reply);
    }

    fn stalled_speech_capture(&self, now: Instant) -> Option<SessionId> {
        self.speech_capture_wait
            .filter(|wait| self.indicator_session == Some(wait.session_id) && now >= wait.deadline)
            .map(|wait| wait.session_id)
    }

    fn speech_model_recovery_allowed(&self) -> bool {
        self.local_speech_enabled()
            && self.speech_route_prefers_local()
            && self.registry.active_session().is_none()
            && self.indicator_session.is_none()
            && !self
                .release_started
                .keys()
                .any(|id| self.registry.phase(*id) == Some(SessionPhase::Processing))
            && self
                .models
                .iter()
                .any(|model| model.catalog_id == self.selected_model_id && model.installed)
            && !self
                .models
                .iter()
                .any(|model| self.downloads.contains_key(&model.catalog_id))
    }

    /// Whether the first translation row that can actually run is ready now.
    /// A cloud-only order must not be blocked on a local model it will never
    /// reach; a local-first order still waits for that model to be warm.
    fn translation_path_ready(&self) -> bool {
        match self
            .translation_providers
            .iter()
            .filter(|status| status.enabled && status.available)
            .min_by_key(|status| status.position)
        {
            Some(status) if status.id == "local" => self.translation_ready,
            Some(_) => self.translation_worker_ready,
            None => self.translation_providers.is_empty() && self.translation_ready,
        }
    }

    fn translation_resources_loaded(&self) -> bool {
        self.translation_loaded_model_id.is_some() || self.translation_compact_pivot_loaded
    }

    fn translation_path_can_start(&self) -> bool {
        if self.translation_path_ready() {
            return true;
        }
        let local_route = match self
            .translation_providers
            .iter()
            .filter(|status| status.enabled && status.available)
            .min_by_key(|status| status.position)
        {
            Some(status) => status.id == "local",
            None => self.translation_providers.is_empty(),
        };
        local_route
            && self.translation_worker_ready
            && self.translation_reload_on_next_use
            && !self.translation_prepare_deferred
            && !self.translation_unloading
    }

    fn translation_waits_for_local(&self) -> bool {
        match self
            .translation_providers
            .iter()
            .filter(|status| status.enabled && status.available)
            .min_by_key(|status| status.position)
        {
            Some(status) => status.id == "local" && !self.translation_ready,
            None => self.translation_providers.is_empty() && !self.translation_ready,
        }
    }

    fn extend_deferred_translation_wait(&mut self, catalog_id: &str, now: Instant) {
        if !self.translation_prepare_deferred
            || self.selected_translation_model_id.as_deref() != Some(catalog_id)
        {
            return;
        }
        let deadline = now + self.translation_model_wait_budget();
        if let Some(wait) = self.queued_selection_translation.as_mut() {
            wait.deadline = wait.deadline.max(deadline);
        }
        #[cfg(feature = "screen-translation")]
        if let Some(wait) = self.queued_screen_translation.as_mut() {
            wait.deadline = wait.deadline.max(deadline);
        }
        if let Some(wait) = self.queued_model_translation.as_mut()
            && wait.catalog_id == catalog_id
            && let Some(previous) = wait.model_wait_deadline.as_mut()
        {
            *previous = (*previous).max(deadline);
        }
    }

    fn translation_model_wait_budget(&self) -> std::time::Duration {
        if self.translation_prepare_deferred {
            worker_supervisor::TRANSLATION_MODEL_PREPARE_DEADLINE
        } else {
            TRANSLATION_DEADLINE
        }
    }

    fn rearm_deferred_translation_if_no_waiters(&mut self) {
        #[cfg(feature = "screen-translation")]
        if self.queued_screen_translation.is_some() {
            return;
        }
        if self.translation_prepare_deferred
            && self.queued_selection_translation.is_none()
            && self
                .queued_model_translation
                .as_ref()
                .is_none_or(|wait| wait.model_wait_deadline.is_none())
        {
            self.translation_reload_on_next_use = true;
        }
    }

    fn model_wait_has_timed_out(&self, now: Instant) -> bool {
        let failure = ModelWaitFailure::Timeout(now);
        #[cfg(feature = "screen-translation")]
        if self
            .queued_screen_translation
            .as_ref()
            .is_some_and(|wait| failure.matches(wait.deadline))
        {
            return true;
        }
        self.queued_selection_translation
            .as_ref()
            .is_some_and(|wait| failure.matches(wait.deadline))
            || self
                .queued_model_translation
                .as_ref()
                .and_then(|queued| queued.model_wait_deadline)
                .is_some_and(|deadline| failure.matches(deadline))
    }

    fn take_failed_selection_wait(
        &mut self,
        failure: ModelWaitFailure,
    ) -> Option<SelectionTranslationRequest> {
        let wait = self
            .queued_selection_translation
            .take_if(|wait| failure.matches(wait.deadline))?;
        self.selection_release_gates
            .remove(&wait.request.request_id);
        Some(wait.request)
    }

    fn take_failed_translator_wait(
        &mut self,
        failure: ModelWaitFailure,
    ) -> Option<QueuedModelTranslation> {
        self.queued_model_translation.take_if(|queued| {
            queued
                .model_wait_deadline
                .is_some_and(|deadline| failure.matches(deadline))
        })
    }

    #[cfg(feature = "screen-translation")]
    fn take_failed_screen_wait(
        &mut self,
        failure: ModelWaitFailure,
    ) -> Option<ScreenTranslationRequest> {
        self.queued_screen_translation
            .take_if(|wait| failure.matches(wait.deadline))
            .map(|wait| wait.request)
    }

    /// Whether the text of the newest dictation is still to come.
    fn dictation_in_progress(&self) -> bool {
        self.registry
            .latest_session()
            .and_then(|session_id| self.registry.phase(session_id))
            .is_some_and(|phase| {
                matches!(phase, SessionPhase::Listening | SessionPhase::Processing)
            })
    }

    fn latest_transcript(&self) -> Option<&Transcript> {
        self.registry
            .latest_transcript()
            .or_else(|| self.history.first().map(|entry| &entry.transcript))
            .or_else(|| {
                self.latest_history_session
                    .and_then(|session_id| self.transcripts.get(&session_id))
            })
    }

    fn request_insert_last(&mut self, target: TargetSnapshot) -> InsertLastResolution {
        if let Some(session_id) = self.registry.latest_session() {
            return match self.registry.phase(session_id) {
                Some(SessionPhase::Completed) => self
                    .registry
                    .transcript(session_id)
                    .or_else(|| self.transcripts.get(&session_id))
                    .cloned()
                    .map_or_else(
                        || self.resolve_latest_completed(target),
                        InsertLastResolution::Insert,
                    ),
                Some(SessionPhase::Listening | SessionPhase::Processing) => {
                    self.pending_insert_last = Some(PendingInsertLast {
                        session_id: Some(session_id),
                        target,
                    });
                    InsertLastResolution::Await(session_id)
                }
                Some(SessionPhase::Cancelled | SessionPhase::Failed) | None => {
                    self.resolve_latest_completed(target)
                }
            };
        }

        self.resolve_latest_completed(target)
    }

    fn resolve_latest_completed(&mut self, target: TargetSnapshot) -> InsertLastResolution {
        if let Some(transcript) = self.latest_transcript().cloned() {
            return InsertLastResolution::Insert(transcript);
        }
        if self.history_loaded {
            return InsertLastResolution::Unavailable("There is no transcript to insert yet.");
        }

        self.pending_insert_last = Some(PendingInsertLast {
            session_id: None,
            target,
        });
        InsertLastResolution::LoadHistory
    }
}

fn remove_retired_visualizer_logs(log_directory: &std::path::Path) {
    for name in [
        "companion-renderer.log",
        "companion-renderer.log.1",
        "companion-renderer.log.2",
    ] {
        if let Err(error) = std::fs::remove_file(log_directory.join(name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            rust_app_core::diagnostics::log_line(&format!(
                "desktop retired_visualizer_cleanup result=deferred file={name} error={error}"
            ));
        }
    }
}

#[cfg(test)]
#[test]
fn startup_removes_only_the_retired_visualizer_log_family() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    for name in [
        "desktop.log",
        "speech.log",
        "companion-renderer.log",
        "companion-renderer.log.1",
        "companion-renderer.log.2",
    ] {
        std::fs::write(directory.join(name), name).unwrap();
    }

    remove_retired_visualizer_logs(directory);
    remove_retired_visualizer_logs(directory);

    let mut remaining: Vec<_> = directory
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    remaining.sort();
    assert_eq!(remaining, ["desktop.log", "speech.log"]);
}

fn main() -> Result<(), Box<dyn Error>> {
    let result = run_desktop();
    if let Err(error) = &result {
        let _ = rust_app_core::diagnostics::initialize(&data_root().join("logs"), "desktop");
        rust_app_core::diagnostics::log_line(&format!("desktop lifecycle=failed error={error}"));
        let _ = rust_app_core::diagnostics::flush();
        if !env::args()
            .skip(1)
            .any(|argument| diagnostic_launch_argument(&argument))
        {
            let title = if rust_platform_windows::user_locale_name().starts_with("ru") {
                "Не удалось запустить SayFlex"
            } else {
                "Could not start SayFlex"
            };
            rust_platform_windows::show_error_dialog(title, &error.to_string());
        }
    }
    result
}

fn diagnostic_launch_argument(argument: &str) -> bool {
    let name = argument.split_once('=').map_or(argument, |(name, _)| name);
    matches!(
        name,
        "--build-id"
            | "--protocol-version"
            | "--screen-replay"
            | "--staging-probe"
            | "--indicator-presentation-probe"
            | "--translation-presentation-probe"
            | "--indicator-preview"
            | "--indicator-preview-live"
            | "--action-preview"
            | "--insertion-notice-preview"
            | "--microphone-notice-preview"
            | "--rewrite-notice-preview"
            | "--rewrite-message-preview"
            | "--service-notice-preview"
            | "--translation-preview"
            | "--layout-preview"
            | "--first-run-preview"
            | "--support-wallet-preview"
            | "--settings-preview"
            | "--settings-scroll-comparison"
            | "--translator-preview"
            | "--screen-translation-preview"
    )
}

#[test]
fn diagnostic_launches_return_errors_without_a_startup_dialog() {
    for argument in [
        "--screen-replay",
        "--staging-probe",
        "--indicator-presentation-probe=10",
        "--first-run-preview=checked",
        "--settings-scroll-comparison",
        "--screen-translation-preview=processing",
    ] {
        assert!(diagnostic_launch_argument(argument), "{argument}");
    }
    for argument in ["--background", "--ui-locale=ru", "--screen-replay-output"] {
        assert!(!diagnostic_launch_argument(argument), "{argument}");
    }
}

fn run_desktop() -> Result<(), Box<dyn Error>> {
    if env::args().any(|argument| argument == "--protocol-version") {
        println!("{PROTOCOL_VERSION}");
        return Ok(());
    }
    if env::args().any(|argument| argument == "--build-id") {
        println!("{BUILD_COMMIT}");
        return Ok(());
    }
    let replay_requested = env::args().any(|argument| argument == "--screen-replay");
    #[cfg(not(all(feature = "inspect", feature = "screen-translation")))]
    if replay_requested {
        return Err(std::io::Error::other(
            "--screen-replay requires inspect and screen-translation features",
        )
        .into());
    }
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    let screen_replay = replay_requested
        .then(ScreenReplayProbe::load_from_environment)
        .transpose()
        .map_err(std::io::Error::other)?
        .map(|probe| Rc::new(RefCell::new(probe)));
    rust_platform_windows::configure_process_error_mode();
    rust_platform_windows::configure_safe_dll_search()?;
    // Before any window: the shell reads the application's identity when the
    // first one appears, and the taskbar's icon follows that identity rather
    // than the window.
    if let Err(error) = rust_platform_windows::name_this_application_to_the_shell() {
        eprintln!("{error}");
    }
    let startup_gate = Arc::new(StartupSessionGate::new());
    let session_event_router = Arc::new(SessionEventRouter::new(Arc::clone(&startup_gate)));
    let session_router_for_monitor = Arc::clone(&session_event_router);
    let _session_end_monitor = rust_platform_windows::SessionEndMonitor::start(move |event| {
        session_router_for_monitor.receive(event);
    })
    .map_err(|error| format!("Windows session-end monitoring is unavailable: {error}"))?;
    configure_ui_backend()?;
    if let Some(cycles) = indicator_presentation_probe_cycles() {
        return run_indicator_presentation_probe(cycles);
    }
    if let Some(cycles) = translation_presentation_probe_cycles() {
        return run_translation_presentation_probe(cycles);
    }
    if env::args().any(|argument| argument == "--staging-probe") {
        return preview_modes::run_staging_probe();
    }
    if let Some(style) = indicator_preview_style() {
        let live_microphone = env::args().any(|argument| {
            argument == "--indicator-preview-live"
                || argument.starts_with("--indicator-preview-live=")
        });
        return run_indicator_preview(style, live_microphone, indicator_preview_slate_surface());
    }
    if env::args().any(|argument| argument == "--action-preview") {
        return run_action_palette_preview();
    }
    if env::args().any(|argument| argument == "--insertion-notice-preview") {
        return preview_modes::run_insertion_notice_preview();
    }
    if env::args().any(|argument| argument == "--microphone-notice-preview") {
        return preview_modes::run_microphone_notice_preview();
    }
    if env::args().any(|argument| argument == "--rewrite-notice-preview") {
        return preview_modes::run_rewrite_notice_preview();
    }
    if let Some(argument) =
        env::args().find(|argument| argument.starts_with("--rewrite-message-preview"))
    {
        return preview_modes::run_rewrite_message_preview(argument.ends_with("=working"));
    }
    if let Some(name) = env::args().find_map(|argument| {
        argument
            .strip_prefix("--service-notice-preview=")
            .map(str::to_owned)
    }) {
        return preview_modes::run_service_notice_preview(&name);
    }
    if let Some(long_text) = translation_preview_mode() {
        return run_translation_preview(long_text);
    }
    if env::args().any(|argument| argument == "--layout-preview") {
        return run_layout_preview();
    }
    if let Some(download_recommended) = settings_preview::requested_first_run_state() {
        return settings_preview::run_first_run_preview(download_recommended);
    }
    if settings_preview::support_wallet_preview_requested() {
        return settings_preview::run_support_wallet_preview();
    }
    if env::args().any(|argument| {
        argument.starts_with("--settings-preview") || argument == "--settings-scroll-comparison"
    }) {
        return settings_preview::run_settings_preview();
    }
    if settings_preview::requested_translator_state().is_some() {
        return settings_preview::run_translator_preview();
    }
    if settings_preview::requested_screen_translation_preview_state().is_some() {
        return settings_preview::run_screen_translation_preview();
    }

    if let Err(error) = rust_app_core::product::migrate_legacy_data_root() {
        eprintln!("SayFlex data migration is deferred: {error}");
    }
    let log_directory = data_root().join("logs");
    let _ = rust_app_core::diagnostics::initialize(&log_directory, "desktop");
    rust_app_core::lifecycle::install_panic_hook();
    let instance_name = format!("Local\\{}", rust_app_core::product::desktop_app_id());
    let Some(_single_instance) =
        rust_platform_windows::SingleInstanceGuard::acquire(&instance_name)?
    else {
        return Ok(());
    };
    remove_retired_visualizer_logs(&log_directory);
    let mut run_session =
        rust_app_core::lifecycle::RunSession::begin(&data_root(), env!("CARGO_PKG_VERSION"))?;
    let settings = SettingsWindow::new()?;
    let first_run_target = Arc::new(Mutex::new(None::<slint::Weak<FirstRunWindow>>));
    // Keep one listener through first run and resolve its target on the UI
    // thread, where a queued activation can follow the window handoff.
    let _activation = {
        let settings = settings.as_weak();
        let first_run_target = Arc::clone(&first_run_target);
        rust_platform_windows::listen_for_activation(&instance_name, move || {
            let settings = settings.clone();
            let first_run_target = Arc::clone(&first_run_target);
            let _ = slint::invoke_from_event_loop(move || {
                let first_run = first_run_target
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(slint::Weak::upgrade);
                if let Some(window) = first_run {
                    if let Some(handle) = slint_window_handle(window.window()) {
                        rust_platform_windows::activate_window(handle);
                    }
                    return;
                }
                let Some(settings) = settings.upgrade() else {
                    return;
                };
                rust_app_core::diagnostics::log_line(
                    "desktop lifecycle=activated_by_second_launch",
                );
                let _ = settings_view::present_settings_window(&settings);
                if let Some(handle) = slint_window_handle(settings.window()) {
                    rust_platform_windows::activate_window(handle);
                }
            });
        })
        .map_err(|error| {
            rust_app_core::diagnostics::log_line(&format!(
                "desktop lifecycle=activation_listener_failed error={error}"
            ));
        })
        .ok()
    };
    settings_view::release_native_window_on_close(&settings);
    if rust_app_core::product::is_test_build() {
        settings.set_window_title("SayFlex Test".into());
    }
    settings.set_app_version(if rust_app_core::product::is_test_build() {
        concat!(env!("CARGO_PKG_VERSION"), " · NVIDIA Test").into()
    } else {
        env!("CARGO_PKG_VERSION").into()
    });
    let support = SupportWindow::new()?;
    support_action::configure_support_window(&support)?;
    let loaded_settings = load_settings();
    let mut saved_settings = loaded_settings.settings;
    #[cfg(feature = "screen-translation")]
    let screenshot_store = {
        let retention = ScreenshotRetention {
            enabled: saved_settings.screenshot_retention_enabled,
            ttl: std::time::Duration::from_secs(
                u64::from(saved_settings.screenshot_retention_hours).saturating_mul(60 * 60),
            ),
            max_bytes: saved_settings.screenshot_retention_max_bytes,
        };
        match ScreenshotStore::open_default(retention) {
            Ok(store) => {
                let store = Arc::new(store);
                let cleanup_store = Arc::clone(&store);
                let _ = std::thread::Builder::new()
                    .name("screen-snapshot-cleanup".to_owned())
                    .spawn(move || {
                        let report = cleanup_store.cleanup(unix_ms());
                        rust_app_core::diagnostics::log_line(&format!(
                            "screen_snapshot_cleanup removed_entries={} removed_orphans={} errors={}",
                            report.removed_entries, report.removed_orphans, report.error_count
                        ));
                    });
                Some(store)
            }
            Err(error) => {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_snapshot_store result=unavailable error={error}"
                ));
                None
            }
        }
    };
    let system_locale = rust_platform_windows::user_locale_name();
    slint::select_bundled_translation(saved_settings.ui_locale.resolved_code(&system_locale))?;
    if loaded_settings.needs_first_run_choice {
        let Some(choice) = first_run::request_first_run_choice(|window| {
            *first_run_target
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(window);
        })?
        else {
            rust_app_core::diagnostics::log_line(
                "desktop lifecycle=startup_aborted reason=first_run_not_confirmed",
            );
            run_session.finish("first_run_not_confirmed");
            return Ok(());
        };
        saved_settings = apply_first_run_choice(saved_settings, choice);
        save_first_run_settings(&saved_settings)?;
    }
    settings.set_today(
        rust_platform_windows::local_date_line_for_locale(
            active_locale(saved_settings.ui_locale).code(),
        )
        .into(),
    );
    let (panel_indicator, transparent_indicator, indicator_animation) = new_recording_indicators()?;
    let settings_preview_animation = new_settings_preview(&settings);
    let panel_indicator_presenter = OverlayPresenter::install_always_renderable(
        panel_indicator.window(),
        "recording_panel_overlay",
        OverlayContract::ClickThrough,
        None,
    )
    .map_err(|error| format!("recording overlay initialization failed: {error}"))?;
    let transparent_indicator_presenter = OverlayPresenter::install_always_renderable(
        transparent_indicator.window(),
        "recording_transparent_overlay",
        OverlayContract::ClickThrough,
        None,
    )
    .map_err(|error| format!("transparent recording overlay initialization failed: {error}"))?;
    let recording_overlays = RecordingOverlays {
        panel: RecordingOverlay {
            indicator: Rc::new(panel_indicator),
            presenter: panel_indicator_presenter,
            transparent: false,
        },
        transparent: RecordingOverlay {
            indicator: Rc::new(transparent_indicator),
            presenter: transparent_indicator_presenter,
            transparent: true,
        },
    };
    indicator_animation
        .borrow_mut()
        .set_style(saved_settings.visualizer_style);
    indicator_animation
        .borrow_mut()
        .set_flow_sphere_palette(saved_settings.flow_sphere_palette);
    indicator_animation
        .borrow_mut()
        .set_pulse_matrix_palette(saved_settings.pulse_matrix_palette);
    recording_overlays.set_style(saved_settings.visualizer_style);
    recording_overlays.set_circular_palette(saved_settings.circular_spectrum_palette);
    recording_overlays.set_broadcast_mic_palette(saved_settings.broadcast_mic_palette);
    recording_overlays.set_writing_slate_surface(saved_settings.writing_slate_surface);
    let chooser = SelectionChooser::new()?;
    let action_palette = ActionPalette::new()?;
    let translation_preview_slot =
        create_translation_preview_slot(saved_settings.translation_blur_radius)
            .map_err(|error| format!("translation preview initialization failed: {error}"))?;
    #[cfg(feature = "screen-translation")]
    let active_screen_editor = Rc::new(RefCell::new(None));
    #[cfg(feature = "screen-translation")]
    let glossary_view = Rc::new(RefCell::new(glossary_view::GlossaryViewState::default()));
    let chooser_presenter = OverlayPresenter::install_always_renderable(
        chooser.window(),
        "selection_chooser_overlay",
        OverlayContract::Interactive,
        None,
    )
    .map_err(|error| format!("selection chooser initialization failed: {error}"))?;
    let action_palette_presenter = OverlayPresenter::install_always_renderable(
        action_palette.window(),
        "action_palette_overlay",
        OverlayContract::Interactive,
        None,
    )
    .map_err(|error| format!("action palette initialization failed: {error}"))?;
    let translation_previews = Rc::new(RefCell::new(TranslationPreviewRegistry {
        current: translation_preview_slot.clone(),
        current_request: None,
        detached: Vec::new(),
        blur_radius: saved_settings.translation_blur_radius,
    }));
    #[cfg(feature = "screen-translation")]
    let screen_result_windows = Rc::new(RefCell::new(ScreenResultWindowRegistry::default()));
    let translator = TranslatorWindow::new()?;
    let tray = AppTray::new()?;
    precreate_indicator(
        &recording_overlays.panel.indicator,
        &recording_overlays.panel.presenter,
        recording_overlays.panel.transparent,
    );
    precreate_indicator(
        &recording_overlays.transparent.indicator,
        &recording_overlays.transparent.presenter,
        recording_overlays.transparent.transparent,
    );
    precreate_action_windows(
        &chooser,
        &chooser_presenter,
        &action_palette,
        &action_palette_presenter,
    );
    precreate_translation_preview(&translation_preview_slot);

    let Some(initial_workers) =
        spawn_initial_workers(&startup_gate, saved_settings.speech_backend_preference)?
    else {
        rust_app_core::diagnostics::log_line(
            "desktop lifecycle=startup_aborted_session_end_confirmed",
        );
        run_session.finish("startup_aborted_session_end_confirmed");
        return Ok(());
    };
    let InitialWorkers {
        job: worker_job,
        input_child,
        input,
        speech_child,
        speech,
        speech_backends,
        translation_child,
        translation,
    } = initial_workers;
    let workers = Rc::new(Workers {
        _job: worker_job,
        input,
        speech,
        translation,
        #[cfg(feature = "screen-translation")]
        ocr: RefCell::new(None),
        input_child: RefCell::new(input_child),
        speech_child: RefCell::new(speech_child),
        speech_backends: RefCell::new(speech_backends),
        translation_child: RefCell::new(translation_child),
        #[cfg(feature = "screen-translation")]
        ocr_child: RefCell::new(None),
        #[cfg(feature = "screen-translation")]
        ocr_request: RefCell::new(worker_supervisor::OcrRequestOwner::default()),
        lifecycle: Cell::new(WorkerLifecycle::Running),
        restart_attempts: RefCell::new(HashMap::new()),
        deferred_exits: RefCell::new(HashMap::new()),
    });
    let selected_model_id = saved_settings
        .selected_model_id
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());
    let openai_route_enabled = saved_settings
        .transcription_providers
        .iter()
        .any(|provider| provider.enabled && matches!(provider.id.as_str(), "groq" | "custom"));
    let output_mode = if selected_model_id == DEFAULT_MODEL
        && saved_settings.output_mode == SpeechOutputMode::TranslateToEnglish
        && !openai_route_enabled
    {
        SpeechOutputMode::OriginalLanguage
    } else {
        saved_settings.output_mode
    };
    let state = Rc::new(RefCell::new(AppState::new(
        selected_model_id.clone(),
        output_mode,
        workers.active_speech_backend(),
        &saved_settings,
    )));
    sync_output_mode(&settings.as_weak(), &state);
    sync_action_settings(&settings.as_weak(), &state);

    initialize_speech_worker(&workers, &state.borrow())?;
    initialize_translation_worker(&workers, &state.borrow(), false)?;

    // A key save that never gets an answer is released with a reason rather
    // than left holding what the user typed. Checked on a slow timer, because
    // the deadline is ten seconds and the map is almost always empty.
    let credential_watch = Timer::default();
    {
        let settings = settings.as_weak();
        let state = Rc::clone(&state);
        let workers = Rc::clone(&workers);
        credential_watch.start(
            TimerMode::Repeated,
            std::time::Duration::from_secs(2),
            move || {
                providers_view::expire_pending_credentials(
                    &settings,
                    &state,
                    &workers,
                    "no answer in time",
                );
            },
        );
    }

    {
        let workers = Rc::clone(&workers);
        support_action::wire_support_with(&settings, &support, move |address| {
            let _ = workers.input.send(&InputHostCommand::CopyText {
                request_id: RequestId::new(),
                text: address.to_owned(),
            });
        });
    }
    wire_settings(
        &settings,
        &translator,
        &translation_previews,
        &state,
        &workers,
        &recording_overlays,
        &indicator_animation,
    );
    let _cuda_setup = {
        let settings_weak = settings.as_weak();
        let activation_state = Rc::clone(&state);
        let activation_workers = Rc::clone(&workers);
        cuda_setup::wire_cuda_setup(&settings, Rc::clone(&state), move || {
            cuda_activation::activate(&settings_weak, &activation_state, &activation_workers)
        })
    };
    #[cfg(feature = "screen-translation")]
    {
        settings_view::wire_contextual_translation_settings(&settings);
        settings.set_screenshot_retention_enabled(saved_settings.screenshot_retention_enabled);
        settings_view::sync_glossary(&settings.as_weak(), &glossary_view.borrow());
    }
    wire_tray(&tray, &settings, &translator, &state, &workers);
    let _update_timers = updates_view::install_page(&settings, &tray, &state);
    wire_chooser(&chooser, &chooser_presenter, &state, &workers);
    wire_action_palette(
        &action_palette,
        &action_palette_presenter,
        &translation_previews,
        &chooser,
        &chooser_presenter,
        &settings,
        &state,
        &workers,
    );
    wire_translator(&translator, &state, &workers);
    let screen_selection = Rc::new(RefCell::new(ScreenSelectionCoordinator::new(
        DesktopSelectionEnvironment::new(Rc::clone(&workers)),
    )));
    let screen_translation = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
    let resource_timer =
        resource_view::wire_resources(&settings, &state, &workers, &screen_translation);
    #[cfg(feature = "screen-translation")]
    let screenshot_cleanup_timer = {
        let timer = Timer::default();
        let cleanup_store = screenshot_store.clone();
        let cleanup_screen_translation = Rc::clone(&screen_translation);
        let cleanup_running = Arc::new(AtomicBool::new(false));
        timer.start(
            TimerMode::Repeated,
            std::time::Duration::from_secs(15 * 60),
            move || {
                let now = unix_ms();
                expire_screen_translation_pixels(
                    &cleanup_screen_translation,
                    now,
                    |request_id| {
                        dispatch_runtime_event(RuntimeEvent::ScreenPixelsExpired { request_id });
                    },
                );
                let Some(store) = cleanup_store.as_ref().map(Arc::clone) else {
                    return;
                };
                if cleanup_running.swap(true, Ordering::AcqRel) {
                    return;
                }
                let running_for_thread = Arc::clone(&cleanup_running);
                if std::thread::Builder::new()
                    .name("screen-snapshot-cleanup".to_owned())
                    .spawn(move || {
                        let report = store.cleanup(now);
                        rust_app_core::diagnostics::log_line(&format!(
                            "screen_snapshot_cleanup removed_entries={} removed_orphans={} errors={}",
                            report.removed_entries, report.removed_orphans, report.error_count
                        ));
                        for request_id in report.removed_request_ids {
                            dispatch_runtime_event(RuntimeEvent::ScreenPixelsExpired { request_id });
                        }
                        running_for_thread.store(false, Ordering::Release);
                    })
                    .is_err()
                {
                    cleanup_running.store(false, Ordering::Release);
                }
            },
        );
        timer
    };
    #[cfg(feature = "screen-translation")]
    let screen_capture_backend =
        Arc::new(rust_platform_windows::screen_capture::WindowsDesktopCaptureBackend::default());
    let worker_watch = Timer::default();
    {
        let state = Rc::clone(&state);
        let screen_translation = Rc::clone(&screen_translation);
        let workers = Rc::clone(&workers);
        worker_watch.start(
            TimerMode::Repeated,
            std::time::Duration::from_secs(5),
            move || {
                let now = Instant::now();
                let stall_file = {
                    let mut state = state.borrow_mut();
                    // Ending the process would also end these.
                    let busy = state.indicator_session.is_some()
                        || state.registry.has_pending_work()
                        || state
                            .models
                            .iter()
                            .any(|model| state.downloads.contains_key(&model.catalog_id));
                    state.files.is_stalled(now, busy)
                };
                let (stall_speech, stall_text, model_wait_timed_out, speech_model_can_recover) = {
                    let state = state.borrow();
                    let stalled_capture = state.stalled_speech_capture(now);
                    let stalled_processing = (state.registry.active_session().is_none()
                        || stalled_capture.is_some())
                        && state.speech_processing_watchdog.is_stalled(
                            state.release_started.iter().filter_map(|(&id, &started)| {
                                (state.registry.phase(id) == Some(SessionPhase::Processing))
                                    .then_some((id, started))
                            }),
                            now,
                        );
                    let speech = stalled_processing
                        || stalled_capture.is_some_and(|session_id| {
                            // Let an older released transcription finish on this
                            // worker before recovering the microphone.
                            !state.release_started.keys().any(|id| {
                                *id != session_id
                                    && state.registry.phase(*id) == Some(SessionPhase::Processing)
                            })
                        });
                    let text = state.pending_translations.values().any(|pending| {
                        let elapsed = pending.started.elapsed();
                        elapsed >= TRANSLATION_DEADLINE
                            && elapsed >= translation_deadline(&pending.source_text)
                    });
                    (
                        speech || stall_file,
                        text,
                        state.model_wait_has_timed_out(now),
                        state.speech_model_recovery_allowed(),
                    )
                };
                if model_wait_timed_out {
                    dispatch_runtime_event(RuntimeEvent::TranslationModelWaitWatchdog);
                }
                let stall_screen = {
                    let screen = screen_translation.borrow();
                    // One long block can take as long as a long text.
                    #[cfg(feature = "screen-translation")]
                    let budget = screen
                        .active_translation_source()
                        .map_or(TRANSLATION_DEADLINE, |(_, _, text)| {
                            translation_deadline(&text)
                        });
                    #[cfg(not(feature = "screen-translation"))]
                    let budget = TRANSLATION_DEADLINE;
                    screen.translation_is_stalled(budget)
                };
                for (kind, stalled) in [
                    (WorkerKind::Speech, stall_speech),
                    (WorkerKind::Translation, stall_text || stall_screen),
                ] {
                    if let Err(error) = workers.terminate_stalled_process(
                        kind,
                        now,
                        stalled,
                        speech_model_can_recover,
                    ) {
                        rust_app_core::diagnostics::log_line(&format!(
                            "worker kind={kind:?} watchdog=termination_failed error={error}"
                        ));
                    }
                }
            },
        );
    }
    let insertion_notice = insertion_notice::InsertionNoticeController::new(&workers)?;
    let microphone_notice = microphone_notice::MicrophoneNoticeController::new()?;
    let dictation_notice = dictation_notice::DictationNoticeController::new(settings.as_weak())?;
    let rewrite = rewrite::RewriteController::new(&state, &workers, settings.as_weak())?;
    install_runtime_handler(RuntimeUi {
        settings: settings.as_weak(),
        recording_overlays: recording_overlays.clone(),
        chooser: chooser.as_weak(),
        chooser_presenter: chooser_presenter.clone(),
        action_palette: action_palette.as_weak(),
        action_palette_presenter: action_palette_presenter.clone(),
        translation_previews: Rc::clone(&translation_previews),
        #[cfg(feature = "screen-translation")]
        screen_result_windows: Rc::clone(&screen_result_windows),
        translator: translator.as_weak(),
        tray: tray.as_weak(),
        state: Rc::clone(&state),
        workers: Rc::clone(&workers),
        indicator_animation: Rc::clone(&indicator_animation),
        insertion_notice,
        microphone_notice,
        dictation_notice,
        rewrite,
        screen_selection,
        screen_translation,
        #[cfg(feature = "screen-translation")]
        active_screen_editor,
        #[cfg(feature = "screen-translation")]
        glossary_view: Rc::clone(&glossary_view),
        #[cfg(feature = "screen-translation")]
        screen_capture_backend,
        #[cfg(feature = "screen-translation")]
        screen_snapshot_io: Rc::new(ScreenSnapshotIo::default()),
        #[cfg(feature = "screen-translation")]
        dense_captures: RefCell::default(),
        #[cfg(feature = "screen-translation")]
        screenshot_store: {
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if screen_replay.as_ref().is_some_and(|probe| {
                let probe = probe.borrow();
                probe.partial_resume.is_none()
                    && !matches!(
                        probe.failure_replay,
                        Some(screen_replay::FailureReplay::MissingImage { .. })
                    )
                    && !std::env::var("SAYFLEX_SCREEN_REPLAY_RETAIN_CAPTURES")
                        .is_ok_and(|value| value == "1")
            }) {
                None
            } else {
                screenshot_store.clone()
            }
            #[cfg(not(all(feature = "inspect", feature = "screen-translation")))]
            screenshot_store.clone()
        },
        #[cfg(all(feature = "inspect", feature = "screen-translation"))]
        screen_replay: screen_replay.clone(),
    });
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    let screen_replay_timer = screen_replay.as_ref().map(|_| {
        let timer = Timer::default();
        timer.start(
            TimerMode::Repeated,
            std::time::Duration::from_millis(250),
            || dispatch_runtime_event(RuntimeEvent::ScreenReplayTick),
        );
        timer
    });
    #[cfg(feature = "screen-translation")]
    {
        let operation_id = glossary_view.borrow_mut().begin_list(None);
        if let Err(error) = workers
            .translation
            .send(&TranslationWorkerCommand::ListGlossary {
                operation_id,
                query: None,
                limit: 500,
            })
        {
            rust_app_core::diagnostics::log_line(&format!(
                "glossary list=start_failed error={error}"
            ));
        }
    }
    session_event_router.attach_runtime();
    let _popup_dismiss_monitor = match rust_platform_windows::PopupDismissMonitor::start(
        |window_handle| {
            dispatch_runtime_event(RuntimeEvent::DismissTranslationPreview(window_handle));
        },
        |window_handle, pinned| {
            dispatch_runtime_event(RuntimeEvent::TranslationPreviewPinChanged {
                window_handle,
                pinned,
            });
        },
        |window_handle, delta| {
            dispatch_runtime_event(RuntimeEvent::ScrollTranslationPreview {
                window_handle,
                delta,
            });
        },
    ) {
        Ok(monitor) => Some(monitor),
        Err(error) => {
            eprintln!("translation popup click-away is unavailable: {error}");
            None
        }
    };
    let animation_timer = start_indicator_animation_with_settings_preview(
        vec![
            recording_overlays.panel.indicator.as_weak(),
            recording_overlays.transparent.indicator.as_weak(),
        ],
        &indicator_animation,
        settings.as_weak(),
        &settings_preview_animation,
    );

    if !env::args().any(|argument| argument == "--background") {
        settings_view::present_settings_window(&settings)?;
    }
    settings.on_animation_wanted(visualizer::wake_animation);
    tray.show()?;
    slint::run_event_loop()?;
    #[cfg(feature = "screen-translation")]
    screen_result_windows.borrow_mut().retire_all("shutdown");
    animation_timer.stop();
    resource_timer.stop();
    worker_watch.stop();
    #[cfg(feature = "screen-translation")]
    screenshot_cleanup_timer.stop();
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    if let Some(timer) = screen_replay_timer.as_ref() {
        timer.stop();
    }
    UI_EVENT_HANDLER.with(|handler| {
        handler.borrow_mut().take();
    });
    workers.shutdown();
    run_session.finish("event_loop_returned");
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    if let Some(replay) = screen_replay {
        match replay.borrow_mut().final_result.take() {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(std::io::Error::other(error).into()),
            None => {
                return Err(std::io::Error::other("screen replay exited without a receipt").into());
            }
        }
    }
    Ok(())
}

fn configure_ui_backend() -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        // The overlays are created hidden while the program starts. An
        // activating first show put the keyboard focus into one of them, and
        // whatever the user typed then went nowhere until the next click.
        // Windows that want the focus ask for it when they are presented.
        .with_winit_window_attributes_hook(|attributes| attributes.with_active(false))
        .select()
}

fn dispatch_runtime_event(event: RuntimeEvent) {
    if let Err(error) = slint::invoke_from_event_loop(move || {
        UI_EVENT_HANDLER.with(|handler| {
            if let Some(handler) = handler.borrow_mut().as_mut() {
                handler(event);
            }
        });
    }) {
        eprintln!("could not dispatch worker event to UI: {error}");
    }
}

fn install_runtime_handler(runtime: RuntimeUi) {
    #[cfg(feature = "screen-translation")]
    if let Some(settings) = runtime.settings.upgrade() {
        settings.set_screenshot_retention_available(runtime.screenshot_store.is_some());
    }
    #[cfg(feature = "screen-translation")]
    if let Some(store) = runtime.screenshot_store.clone() {
        let io = Rc::downgrade(&runtime.screen_snapshot_io);
        runtime
            .screen_translation
            .borrow_mut()
            .on_discard_checkpoint(move |checkpoint| {
                if let Some(io) = io.upgrade() {
                    io.persist_checkpoint(Arc::clone(&store), checkpoint);
                }
            });
    }
    UI_EVENT_HANDLER.with(|handler| {
        *handler.borrow_mut() = Some(Box::new(move |event| {
            handle_runtime_event(event, &runtime);
        }));
    });
}

#[cfg(all(feature = "inspect", feature = "screen-translation"))]
fn drive_screen_replay(runtime: &RuntimeUi) {
    enum Action {
        Start(RequestId),
        Dismiss(u64),
        OpenStored,
        OpenCrashCheckpoint,
        PartialResume(screen_replay::ResumeAction),
        DeliverHeld(Vec<TranslationWorkerEvent>),
        ExportDialog {
            handle: u64,
            step: screen_replay::ExportReplayAction,
        },
    }
    let Some(probe) = runtime.screen_replay.as_ref() else {
        return;
    };
    #[cfg(windows)]
    if probe.borrow().archive_source_edit.is_some() {
        screen_replay::archive_source_edit::drive(runtime, probe);
        return;
    }
    let failure_replay = probe.borrow().failure_replay;
    if let Some(failure) = failure_replay {
        failure.drive(runtime, probe);
        return;
    }
    let mut action = None;
    {
        let mut probe = probe.borrow_mut();
        if probe.final_result.is_some() {
            return;
        }
        if probe.started.elapsed() > std::time::Duration::from_secs(600) {
            probe.finish(Err("replay exceeded its 10-minute deadline".into()));
            return;
        }
        let Some(step) = probe.step() else {
            probe.finish(Ok(()));
            return;
        };
        let step_number = probe.index + 1;
        match probe.phase {
            ReplayPhase::Ready => {
                if step == ReplayStep::PartialResume {
                    let store_available = runtime.screenshot_store.is_some();
                    let retention_enabled = runtime.state.borrow().screenshot_retention_enabled;
                    if !store_available || !retention_enabled {
                        probe.finish(Err(format!(
                            "partial resume requires screenshot storage: store_available={store_available} retention_enabled={retention_enabled}"
                        )));
                        return;
                    }
                }
                let (ready, provider, selected_model, selected_tier, local_loaded) = {
                    let state = runtime.state.borrow();
                    let provider = state
                        .translation_providers
                        .iter()
                        .filter(|status| status.enabled && status.available)
                        .min_by_key(|status| status.position)
                        .map(|status| status.id.clone())
                        .unwrap_or_else(|| "local".to_owned());
                    (
                        state.translation_path_ready(),
                        provider,
                        state.selected_translation_model_id.clone(),
                        state.selected_translation_tier,
                        state.translation_ready,
                    )
                };
                if !ready {
                    return;
                }
                let loaded_model = probe.loaded_model_id.clone();
                if provider != "local"
                    || selected_model.is_none()
                    || !local_loaded
                    || loaded_model != selected_model
                {
                    probe.finish(Err(format!(
                        "replay requires selected, loaded local model; provider={provider} model={selected_model:?} loaded_model={loaded_model:?} loaded={local_loaded}"
                    )));
                    return;
                }
                if probe.index == 0 {
                    probe.record(format!("provider={provider} selected_model={selected_model:?} loaded_model={loaded_model:?} tier={selected_tier:?}"));
                }
                let crash_capture = probe
                    .partial_resume
                    .as_ref()
                    .and_then(|resume| resume.reopening_capture());
                let request_id = crash_capture.unwrap_or_else(RequestId::new);
                probe.request_id = Some(request_id);
                #[cfg(windows)]
                probe.reset_result_observations();
                probe.completed = false;
                probe.translation_dispatched = false;
                probe.cancel_ack = false;
                probe.failure_kind = None;
                probe.failure = None;
                probe.phase = ReplayPhase::Awaiting(Instant::now());
                probe.record(format!(
                    "step={step_number} kind={step:?} request={request_id} started"
                ));
                action = Some(if crash_capture.is_some() {
                    Action::OpenCrashCheckpoint
                } else {
                    Action::Start(request_id)
                });
            }
            ReplayPhase::Awaiting(since) => {
                let request_id = probe.request_id.expect("active replay request");
                if since.elapsed() > std::time::Duration::from_secs(120) {
                    probe.finish(Err(format!(
                        "step={step_number} request={request_id} timed out"
                    )));
                    return;
                }
                match step {
                    ReplayStep::PartialResume => {
                        if let Some(failure) = probe.failure.clone() {
                            probe.finish(Err(format!("partial resume worker failed: {failure}")));
                            return;
                        }
                        match probe
                            .partial_resume
                            .as_mut()
                            .expect("partial resume mode")
                            .poll(runtime)
                        {
                            Ok(Some((next, message))) => {
                                probe.record(message);
                                action = Some(Action::PartialResume(next));
                            }
                            Ok(None) => {}
                            Err(error) => probe.finish(Err(error)),
                        }
                    }
                    ReplayStep::Normal => {
                        if let Some(failure) = probe.failure.as_ref() {
                            let failure = failure.clone();
                            probe.finish(Err(format!(
                                "normal request={request_id} failed: {failure}"
                            )));
                            return;
                        }
                        let slot = runtime
                            .screen_result_windows
                            .borrow()
                            .slot_for_request(request_id);
                        #[cfg(windows)]
                        if let Some(slot) = slot.as_ref() {
                            probe.observe_result_window(slot);
                            if probe.final_result.is_some() {
                                return;
                            }
                        }
                        let hold_for_export = probe
                            .export
                            .as_ref()
                            .is_some_and(screen_replay::ExportReplay::holds_partial_result);
                        #[cfg(windows)]
                        let (spaced_paint, ready_to_finish) = if probe.checks_spaced_paint() {
                            let mut finished = false;
                            if let Some(slot) = slot.as_ref() {
                                match probe.poll_spaced_paint(slot) {
                                    Ok(screen_replay::SpacedPaintAction::Wait) => {}
                                    Ok(screen_replay::SpacedPaintAction::Deliver(event)) => {
                                        action = Some(Action::DeliverHeld(vec![event]));
                                    }
                                    Ok(screen_replay::SpacedPaintAction::Complete) => {
                                        finished = true
                                    }
                                    Err(error) => {
                                        probe.finish(Err(error));
                                        return;
                                    }
                                }
                            }
                            (true, finished)
                        } else {
                            (false, true)
                        };
                        #[cfg(not(windows))]
                        let (spaced_paint, ready_to_finish) = (false, true);
                        if !hold_for_export && !spaced_paint {
                            match probe.release_after_partial_frame() {
                                Ok(Some(events)) => action = Some(Action::DeliverHeld(events)),
                                Ok(None) => {}
                                Err(error) => {
                                    probe.finish(Err(error));
                                    return;
                                }
                            }
                        }
                        if ready_to_finish
                            && probe.translation_dispatched
                            && let Some(slot) = slot
                            && slot.window.get_prepared()
                            && slot.handle() != 0
                            && (probe.completed
                                || (hold_for_export
                                    && slot.is_presented()
                                    && slot.window.get_screen_translating()
                                    && slot.window.get_screen_copy_ready_blocks() > 0))
                        {
                            probe.record(format!(
                                "step={step_number} request={request_id} result_presented hwnd={}",
                                slot.handle()
                            ));
                            probe.phase = ReplayPhase::HoldingResult {
                                since: Instant::now(),
                                handle: slot.handle(),
                            };
                        }
                    }
                    ReplayStep::SelectionTimeout => {
                        let slot = runtime
                            .translation_previews
                            .borrow()
                            .slot_for_request(request_id);
                        if let Some(slot) = slot
                            && slot.preview.get_prepared()
                            && slint_window_handle(slot.preview.window())
                                .is_some_and(|handle| slot.presenter.is_presented_at(handle))
                        {
                            probe.record(format!("step={step_number} request={request_id} selection_timeout_presented"));
                            probe.phase = ReplayPhase::RestoredAfterTimeout(Instant::now());
                            action = Some(Action::OpenStored);
                        }
                    }
                    ReplayStep::WorkerFailure => {
                        if probe.completed {
                            probe.finish(Err(format!(
                                "worker-failure request={request_id} unexpectedly completed"
                            )));
                            return;
                        }
                        let slot = runtime
                            .translation_previews
                            .borrow()
                            .slot_for_request(request_id);
                        if probe.translation_dispatched
                            && probe.failure_kind
                                == Some(TranslationFailureKind::UnsupportedRequest)
                            && let Some(slot) = slot
                            && slot.preview.get_prepared()
                        {
                            let handle = slint_window_handle(slot.preview.window()).unwrap_or(0);
                            if handle != 0 && slot.presenter.is_presented_at(handle) {
                                probe.record(format!("step={step_number} request={request_id} failure_presented hwnd={handle}"));
                                probe.phase = ReplayPhase::Closing(Instant::now());
                                action = Some(Action::Dismiss(handle));
                            }
                        }
                    }
                    ReplayStep::CancelAfterDispatch => {
                        if let Some(failure) = probe.failure.clone() {
                            probe.finish(Err(format!(
                                "cancel request={request_id} failed before dismissal: {failure}"
                            )));
                        }
                    }
                }
            }
            ReplayPhase::RestoredAfterTimeout(since) => {
                let compact_active = runtime
                    .translation_previews
                    .borrow()
                    .current()
                    .presenter
                    .has_active_presentation();
                let restored = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(probe.restored_request_id.expect("stored replay result"));
                if !compact_active
                    && let Some(restored) = restored
                    && restored.window.get_prepared()
                    && restored.handle() != 0
                {
                    let handle = restored.handle();
                    probe.record(format!("step={step_number} restored_result_presented hwnd={handle} compact_retired=true"));
                    probe.phase = ReplayPhase::HoldingResult {
                        since: Instant::now(),
                        handle,
                    };
                } else if since.elapsed() > std::time::Duration::from_secs(15) {
                    probe.finish(Err(
                        "stored result did not replace the stale compact preview".into(),
                    ));
                    return;
                }
            }
            ReplayPhase::HoldingResult { since, handle } => {
                if probe.export.is_some() {
                    let slot = runtime
                        .screen_result_windows
                        .borrow()
                        .slot_by_handle(handle);
                    let Some(slot) = slot else {
                        probe.finish(Err("export result window was closed".into()));
                        return;
                    };
                    if probe
                        .export
                        .as_ref()
                        .is_some_and(screen_replay::ExportReplay::partial_file_checks_complete)
                    {
                        if probe.completed && !slot.window.get_screen_translating() {
                            probe.record(format!(
                                "export completed owner={handle} translation_finished=true"
                            ));
                            probe.finish(Ok(()));
                            return;
                        }
                        match probe.release_after_partial_frame() {
                            Ok(Some(events)) => action = Some(Action::DeliverHeld(events)),
                            Ok(None) => {}
                            Err(error) => probe.finish(Err(error)),
                        }
                    } else {
                        let output = probe.output.clone();
                        match probe.export.as_mut().unwrap().poll(&slot, &output, runtime) {
                            Ok(Some((next, message))) => {
                                probe.record(message);
                                if let Some(next) = next {
                                    action = Some(Action::ExportDialog { handle, step: next });
                                }
                            }
                            Ok(None) => {}
                            Err(error) => probe.finish(Err(error)),
                        }
                    }
                } else {
                    #[cfg(windows)]
                    if let Some(slot) = runtime
                        .screen_result_windows
                        .borrow()
                        .slot_by_handle(handle)
                    {
                        probe.observe_result_window(&slot);
                        if probe.final_result.is_some() {
                            return;
                        }
                    }
                    #[cfg(windows)]
                    if probe.checks_terminal_editor() {
                        let target = runtime
                            .screen_result_windows
                            .borrow()
                            .slot_by_handle(handle);
                        match target
                            .as_ref()
                            .ok_or_else(|| {
                                "terminal result closed before opening the editor".to_owned()
                            })
                            .and_then(|slot| probe.terminal_editor_target(slot))
                        {
                            Ok(block_index) => {
                                probe.phase = ReplayPhase::CheckingTerminalEditor {
                                    since: Instant::now(),
                                    handle,
                                    block_index,
                                };
                                // This opt-in branch invokes the same Slint callback as a user edit.
                                let slot = target.expect("verified terminal editor target");
                                drop(probe);
                                slot.window.invoke_screen_block_edit_requested(block_index);
                            }
                            Err(error) => probe.finish(Err(error)),
                        }
                        return;
                    }
                    let first_result_hold_ms = std::env::var("SAYFLEX_SCREEN_REPLAY_FIRST_HOLD_MS")
                        .ok()
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(4_000)
                        .clamp(1_000, 120_000);
                    let hold_ms = if probe.index == 0 {
                        first_result_hold_ms
                    } else {
                        4_000
                    };
                    if since.elapsed() >= std::time::Duration::from_millis(hold_ms) {
                        #[cfg(windows)]
                        if step == ReplayStep::Normal && !probe.visible_result_seen() {
                            probe.finish(Err(format!(
                                "step={step_number} result hwnd={handle} never became visible"
                            )));
                            return;
                        }
                        probe.phase = ReplayPhase::Closing(Instant::now());
                        action = Some(Action::Dismiss(handle));
                    }
                }
            }
            #[cfg(windows)]
            ReplayPhase::CheckingTerminalEditor {
                since,
                handle,
                block_index,
            } => {
                let slot = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_by_handle(handle);
                match slot
                    .as_ref()
                    .ok_or_else(|| "terminal result closed during editor check".to_owned())
                    .and_then(|slot| probe.verify_terminal_editor(slot, block_index))
                {
                    Ok(true) => {
                        probe.phase = ReplayPhase::Closing(Instant::now());
                        action = Some(Action::Dismiss(handle));
                    }
                    Ok(false) if since.elapsed() < std::time::Duration::from_secs(5) => {}
                    Ok(false) => probe.finish(Err("terminal row did not open its editor".into())),
                    Err(error) => probe.finish(Err(error)),
                }
            }
            ReplayPhase::Closing(since) | ReplayPhase::CancelClosing(since) => {
                let request_id = probe.request_id.expect("closing replay request");
                if step == ReplayStep::CancelAfterDispatch {
                    if probe.completed || probe.failure.is_some() {
                        probe.finish(Err(format!(
                            "cancel request={request_id} received late completion or failure"
                        )));
                        return;
                    }
                    if since.elapsed() > std::time::Duration::from_secs(15) && !probe.cancel_ack {
                        probe.finish(Err(format!("cancel request={request_id} received no matching worker Cancelled acknowledgment")));
                        return;
                    }
                }
                let result_request = if step == ReplayStep::SelectionTimeout {
                    probe.restored_request_id.expect("stored replay result")
                } else {
                    request_id
                };
                let result_gone = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(result_request)
                    .is_none();
                let document_gone = runtime
                    .screen_translation
                    .borrow()
                    .result_snapshot(request_id)
                    .is_err()
                    && (result_request == request_id
                        || runtime
                            .screen_translation
                            .borrow()
                            .result_snapshot(result_request)
                            .is_err());
                let compact_gone = runtime
                    .translation_previews
                    .borrow()
                    .slot_for_request(request_id)
                    .is_none();
                if result_gone
                    && document_gone
                    && compact_gone
                    && since.elapsed() >= std::time::Duration::from_secs(1)
                    && (step != ReplayStep::CancelAfterDispatch || probe.cancel_ack)
                {
                    probe.record(format!("step={step_number} request={request_id} closed"));
                    probe.index += 1;
                    probe.request_id = None;
                    probe.phase = ReplayPhase::Ready;
                } else if since.elapsed() > std::time::Duration::from_secs(15) {
                    probe.finish(Err(format!("step={step_number} request={request_id} retained a result, document, or compact preview")));
                    return;
                }
            }
        }
    }
    match action {
        Some(Action::ExportDialog {
            handle,
            step: screen_replay::ExportReplayAction::SelectMode(mode),
        }) => handle_runtime_event(
            RuntimeEvent::ScreenViewModeChanged {
                window_handle: handle,
                mode,
            },
            runtime,
        ),
        Some(Action::ExportDialog {
            handle,
            step: screen_replay::ExportReplayAction::Open(kind),
        }) => {
            if kind == "translated" {
                handle_runtime_event(
                    RuntimeEvent::ScreenViewModeChanged {
                        window_handle: handle,
                        mode: 2,
                    },
                    runtime,
                );
            }
            let slot = runtime
                .screen_result_windows
                .borrow()
                .slot_by_handle(handle);
            if let Some(slot) = slot {
                slot.window.invoke_screen_save_file_requested(kind.into());
            }
        }
        Some(Action::ExportDialog {
            step: screen_replay::ExportReplayAction::Finished,
            ..
        }) => {
            probe.borrow_mut().finish(Ok(()));
        }
        Some(Action::OpenCrashCheckpoint) => {
            handle_runtime_event(RuntimeEvent::OpenLatestScreenTranslation, runtime)
        }
        Some(Action::PartialResume(screen_replay::ResumeAction::AwaitExternalStop)) => {}
        Some(Action::PartialResume(screen_replay::ResumeAction::CloseAndOpen(handle))) => {
            let original = probe.borrow().request_id.expect("active original replay");
            handle_runtime_event(RuntimeEvent::DismissTranslationPreview(handle), runtime);
            if runtime
                .screen_result_windows
                .borrow()
                .slot_for_request(original)
                .is_some()
                || runtime
                    .screen_translation
                    .borrow()
                    .display_snapshot(original)
                    .is_ok()
            {
                probe.borrow_mut().finish(Err(
                    "close retained the live result; restore would bypass disk".into(),
                ));
                return;
            }
            handle_runtime_event(RuntimeEvent::OpenLatestScreenTranslation, runtime);
        }
        Some(Action::PartialResume(screen_replay::ResumeAction::Retry(handle))) => {
            handle_runtime_event(
                RuntimeEvent::ScreenTranslationRetryRequested {
                    window_handle: handle,
                },
                runtime,
            );
            #[cfg(windows)]
            {
                let check = probe
                    .borrow()
                    .partial_resume
                    .as_ref()
                    .expect("partial resume mode")
                    .confirm_retry_waiting(runtime);
                match check {
                    Ok(true) => probe
                        .borrow_mut()
                        .record("retry_predecessor_visible=true retiring_commands_detached=true"),
                    Ok(false) => {}
                    Err(error) => {
                        probe.borrow_mut().finish(Err(error));
                        return;
                    }
                }
            }
            let delayed = probe
                .borrow_mut()
                .partial_resume
                .as_mut()
                .expect("partial resume mode")
                .take_stale_events();
            match delayed {
                Ok(events) => {
                    let count = events.len();
                    for event in events {
                        handle_translation_event(event, runtime);
                    }
                    probe
                        .borrow_mut()
                        .record(format!("stale_original_events_delivered={count}"));
                }
                Err(error) => probe.borrow_mut().finish(Err(error)),
            }
        }
        #[cfg(windows)]
        Some(Action::PartialResume(screen_replay::ResumeAction::RetryRevealVerified)) => {}
        Some(Action::PartialResume(screen_replay::ResumeAction::Finished)) => {
            probe.borrow_mut().finish(Ok(()));
        }
        Some(Action::DeliverHeld(events)) => {
            for event in events {
                handle_translation_event(event, runtime);
            }
        }
        Some(Action::Start(request_id)) => handle_input_event(
            InputHostEvent::ScreenCaptureRequested { request_id },
            runtime,
        ),
        Some(Action::Dismiss(handle)) => {
            handle_runtime_event(RuntimeEvent::DismissTranslationPreview(handle), runtime)
        }
        Some(Action::OpenStored) => {
            let restored = ScreenshotStore::open_default(ScreenshotRetention::default())
                .and_then(|store| store.load_latest_result(unix_ms()))
                .map_err(|error| error.to_string());
            match restored {
                Ok(Some(result)) => {
                    let restored_request = result.document.request_id();
                    probe.borrow_mut().restored_request_id = Some(restored_request);
                    finish_open_latest_screen_translation(Ok(Some(result)), runtime)
                }
                Ok(None) => probe
                    .borrow_mut()
                    .finish(Err("stored completed result is unavailable".into())),
                Err(error) => probe.borrow_mut().finish(Err(format!(
                    "could not load stored completed result: {error}"
                ))),
            }
        }
        None => {}
    }
}

#[cfg(feature = "screen-translation")]
fn sync_glossary_settings(runtime: &RuntimeUi) {
    settings_view::sync_glossary(&runtime.settings, &runtime.glossary_view.borrow());
}

#[cfg(feature = "screen-translation")]
fn request_glossary_list(query: String, runtime: &RuntimeUi) {
    let query = query.trim().to_owned();
    let operation_id = runtime
        .glossary_view
        .borrow_mut()
        .begin_list((!query.is_empty()).then(|| query.clone()));
    if let Err(error) = runtime
        .workers
        .translation
        .send(&TranslationWorkerCommand::ListGlossary {
            operation_id,
            query: (!query.is_empty()).then_some(query),
            limit: 500,
        })
    {
        set_status_problem(&runtime.settings, &error.to_string());
    }
}

#[cfg(feature = "screen-translation")]
fn update_glossary_entry(
    entry_id: String,
    source: String,
    translation: String,
    runtime: &RuntimeUi,
) {
    let source = source.trim().to_owned();
    let translation = translation.trim().to_owned();
    if source.is_empty() || translation.is_empty() {
        set_status_problem(
            &runtime.settings,
            "Glossary source and translation cannot be empty.",
        );
        return;
    }
    let entry_id = rust_protocol::GlossaryEntryId::from(entry_id);
    let Some(existing) = runtime
        .glossary_view
        .borrow()
        .entries()
        .iter()
        .find(|entry| entry.entry_id == entry_id)
        .cloned()
    else {
        set_status_problem(
            &runtime.settings,
            "This glossary entry is no longer available.",
        );
        return;
    };
    let draft = GlossaryEntryDraft {
        source_phrase: source,
        approved_translation: translation,
        source_language: existing.source_language,
        target_language: existing.target_language,
        example: existing.examples.first().cloned().unwrap_or_default(),
        context: existing.context,
        origin: existing.origin,
    };
    send_glossary_action(
        glossary_view::GlossaryAction::Update {
            entry_id,
            draft: Box::new(draft),
        },
        runtime,
    );
}

#[cfg(feature = "screen-translation")]
fn delete_glossary_entry(entry_id: String, runtime: &RuntimeUi) {
    send_glossary_action(
        glossary_view::GlossaryAction::Delete(rust_protocol::GlossaryEntryId::from(entry_id)),
        runtime,
    );
}

#[cfg(feature = "screen-translation")]
fn retry_glossary_action(runtime: &RuntimeUi) {
    let Some(pending) = runtime.glossary_view.borrow_mut().retry() else {
        return;
    };
    dispatch_glossary_action(pending.operation_id, pending.action, runtime);
}

#[cfg(feature = "screen-translation")]
fn send_glossary_action(action: glossary_view::GlossaryAction, runtime: &RuntimeUi) {
    let operation_id = runtime
        .glossary_view
        .borrow_mut()
        .begin_action(action.clone());
    dispatch_glossary_action(operation_id, action, runtime);
}

#[cfg(feature = "screen-translation")]
fn dispatch_glossary_action(
    operation_id: RequestId,
    action: glossary_view::GlossaryAction,
    runtime: &RuntimeUi,
) {
    let command = match action {
        glossary_view::GlossaryAction::Update { entry_id, draft } => {
            TranslationWorkerCommand::UpdateGlossaryEntry {
                operation_id,
                entry_id,
                entry: *draft,
            }
        }
        glossary_view::GlossaryAction::Delete(entry_id) => {
            TranslationWorkerCommand::DeleteGlossaryEntry {
                operation_id,
                entry_id,
            }
        }
    };
    if let Err(error) = runtime.workers.translation.send(&command) {
        runtime
            .glossary_view
            .borrow_mut()
            .apply_failure(operation_id, error.to_string(), true);
        sync_glossary_settings(runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn update_screenshot_retention(enabled: bool, runtime: &RuntimeUi) {
    if enabled && runtime.screenshot_store.is_none() {
        return;
    }
    let apply_retention = || {
        let retention = {
            let mut state = runtime.state.borrow_mut();
            state.screenshot_retention_enabled = enabled;
            ScreenshotRetention {
                enabled,
                ttl: std::time::Duration::from_secs(
                    u64::from(state.screenshot_retention_hours).saturating_mul(60 * 60),
                ),
                max_bytes: state.screenshot_retention_max_bytes,
            }
        };
        if let Some(store) = &runtime.screenshot_store {
            store.set_retention(retention);
        }
    };

    // Stop taking new history entries immediately. Start only after the
    // requested opt-in is durable.
    if !enabled {
        apply_retention();
    }
    let saved =
        settings_document::save_screenshot_retention(&runtime.state.borrow(), enabled).is_ok();
    if enabled && saved {
        apply_retention();
    }
    if let Some(settings) = runtime.settings.upgrade() {
        settings
            .set_screenshot_retention_enabled(runtime.state.borrow().screenshot_retention_enabled);
        let problem = if saved {
            ""
        } else {
            state_text(&runtime.state, UiText::SettingsSaveFailed)
        };
        settings.set_screenshot_retention_problem(problem.into());
    }
}

#[cfg(feature = "screen-translation")]
fn delete_stored_screenshots(runtime: &RuntimeUi) {
    let Some(store) = runtime.screenshot_store.as_ref().map(Arc::clone) else {
        dispatch_runtime_event(RuntimeEvent::StoredScreenshotsDeleted(Ok(0)));
        return;
    };
    if let Err(error) = std::thread::Builder::new()
        .name("screen-snapshot-delete-all".to_owned())
        .spawn(move || {
            dispatch_runtime_event(RuntimeEvent::StoredScreenshotsDeleted(
                store.delete_all().map_err(|error| error.to_string()),
            ));
        })
    {
        dispatch_runtime_event(RuntimeEvent::StoredScreenshotsDeleted(Err(
            error.to_string()
        )));
    }
}

#[cfg(feature = "screen-translation")]
fn finish_delete_stored_screenshots(result: Result<usize, String>, runtime: &RuntimeUi) {
    match result {
        Ok(removed) => {
            expire_screen_translation_pixels(&runtime.screen_translation, u64::MAX, |request_id| {
                invalidate_screen_result_pixels(request_id, runtime)
            });
            rust_app_core::diagnostics::log_line(&format!(
                "screen_snapshot_delete_all removed={removed}"
            ));
        }
        Err(error) => set_status_problem(&runtime.settings, &error),
    }
}

/// How often the frame timer asks which display it is drawing for.
const DISPLAY_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

fn start_indicator_animation(
    indicators: Vec<slint::Weak<RecordingIndicator>>,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
) -> Rc<Timer> {
    start_indicator_animation_with_optional_settings_preview(indicators, indicator_animation, None)
}

fn start_indicator_animation_with_settings_preview(
    indicators: Vec<slint::Weak<RecordingIndicator>>,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
    settings: slint::Weak<SettingsWindow>,
    settings_preview_animation: &Rc<RefCell<IndicatorAnimation>>,
) -> Rc<Timer> {
    start_indicator_animation_with_optional_settings_preview(
        indicators,
        indicator_animation,
        Some((settings, Rc::clone(settings_preview_animation))),
    )
}

fn start_indicator_animation_with_optional_settings_preview(
    indicators: Vec<slint::Weak<RecordingIndicator>>,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
    settings_preview: Option<(slint::Weak<SettingsWindow>, Rc<RefCell<IndicatorAnimation>>)>,
) -> Rc<Timer> {
    let timer = Rc::new(Timer::default());
    let indicator_animation = Rc::clone(indicator_animation);
    // One buffer, refilled. This runs on every frame on the same thread that
    // draws the interface and handles its events, and allocated two
    // vectors every time round: one for the upgraded handles and one holding
    // references into the first.
    let live = RefCell::new(Vec::with_capacity(indicators.len()));
    let own_timer = Rc::downgrade(&timer);
    let mut display_checked = None::<Instant>;
    timer.start(TimerMode::Repeated, INDICATOR_FRAME_INTERVAL, move || {
        let mut live = live.borrow_mut();
        live.clear();
        live.extend(indicators.iter().filter_map(slint::Weak::upgrade));
        indicator_animation.borrow_mut().tick(&live);
        let mut previewing = None;
        if let Some((settings, settings_preview_animation)) = &settings_preview
            && let Some(settings) = settings.upgrade()
        {
            let mut preview = settings_preview_animation.borrow_mut();
            preview.tick_settings_preview(&settings);
            if !preview.is_hidden() {
                previewing = Some(settings);
            }
        }
        let Some(timer) = own_timer.upgrade() else {
            return;
        };
        let animation = indicator_animation.borrow();
        // Nothing on screen moves: sleep until a recording starts or the
        // visualizer page is shown (`visualizer::wake_animation`).
        if previewing.is_none() && animation.is_hidden() {
            timer.stop();
            return;
        }
        // The display decides how many frames can be seen. The recording window
        // reaches its display only after the first frame, so ask again.
        if display_checked.is_none_or(|checked| checked.elapsed() >= DISPLAY_CHECK_INTERVAL) {
            display_checked = Some(Instant::now());
            // The recording comes first when both are shown on two displays:
            // frames its display cannot show would hold it up.
            let interval = live
                .iter()
                .find(|indicator| animation.draws_on(indicator))
                .map(|indicator| visualizer::window_frame_interval(indicator.window()))
                .or_else(|| {
                    previewing.map(|settings| visualizer::window_frame_interval(settings.window()))
                })
                .unwrap_or(INDICATOR_FRAME_INTERVAL);
            if timer.interval() != interval {
                timer.set_interval(interval);
            }
        }
    });
    let waking_timer = Rc::downgrade(&timer);
    visualizer::set_animation_waker(Rc::new(move || {
        if let Some(timer) = waking_timer.upgrade()
            && !timer.running()
        {
            timer.restart();
        }
    }));
    timer
}

fn handle_runtime_event(event: RuntimeEvent, runtime: &RuntimeUi) {
    apply_runtime_event(event, runtime);
    release_ended_dictation(runtime);
}

/// Tells the input host when a dictation stopped recording for any reason
/// other than its shortcut: it was refused, reached the time limit, or the
/// microphone or a worker failed. A hands-free recording has no key release to
/// report that, so its next press would otherwise count as the end of it.
fn release_ended_dictation(runtime: &RuntimeUi) {
    let ended = {
        let mut state = runtime.state.borrow_mut();
        let AppState {
            open_gesture_session,
            registry,
            ..
        } = &mut *state;
        open_gesture_session
            .take_if(|session| registry.phase(*session) != Some(SessionPhase::Listening))
    };
    if let Some(session_id) = ended {
        let _ = runtime
            .workers
            .input
            .send(&InputHostCommand::ReleaseDictation { session_id });
    }
}

fn apply_runtime_event(event: RuntimeEvent, runtime: &RuntimeUi) {
    let Some(event) = event.filter_current_worker(|kind, instance_id| {
        runtime.workers.is_current_instance(kind, instance_id)
    }) else {
        return;
    };
    match event {
        RuntimeEvent::ReplacementBlocked { request_id } => {
            offer_unplaced_replacement(request_id, UiText::InsertFailedModifiersBusy, runtime);
        }
        RuntimeEvent::Input { event, .. } => {
            if !runtime.rewrite.handle_input(&event) {
                handle_input_event(event, runtime);
            }
        }
        #[cfg(all(feature = "inspect", feature = "screen-translation"))]
        RuntimeEvent::ScreenReplayTick => drive_screen_replay(runtime),
        RuntimeEvent::ScreenSelectionPointer(event) => {
            let terminal = runtime.screen_selection.borrow_mut().handle_pointer(event);
            if let Some(terminal) = terminal {
                handle_screen_selection_terminal(terminal, runtime);
            }
        }
        RuntimeEvent::ScreenSelectionWatchdog { request_id } => {
            let terminal = runtime
                .screen_selection
                .borrow_mut()
                .watchdog_expired(request_id);
            if let Some(terminal) = terminal {
                handle_screen_selection_terminal(terminal, runtime);
            }
        }
        RuntimeEvent::ScreenSelectionSurfacesReady { request_id } => {
            let terminal = runtime
                .screen_selection
                .borrow_mut()
                .surfaces_ready(request_id);
            if let Some(terminal) = terminal {
                handle_screen_selection_terminal(terminal, runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenCaptureOverdue(request_id) => {
            // The thread may still answer. Its result is stale from now on, and
            // the next capture does not wait for it.
            runtime.screen_capture_backend.abandon_stuck_capture();
            if !runtime.screen_translation.borrow().is_selecting(request_id) {
                return;
            }
            runtime.screen_translation.borrow_mut().complete(request_id);
            show_screen_translation_outcome(
                request_id,
                None,
                ScreenTranslationOutcome::CaptureUnavailable,
                runtime,
            );
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=capture result=overdue"
            ));
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenCapturePrepared {
            request_id,
            physical_capture,
            result,
        } => {
            // The physical worker has stopped sampling, including for a stale
            // or failed request. Another worker can still own its own hold.
            // Without a hold the request was overdue, and the user has heard so.
            let overdue = physical_capture.is_none();
            drop(physical_capture);
            runtime.screen_capture_backend.expire_reuse_frames();
            let capture_backend = Arc::clone(&runtime.screen_capture_backend);
            Timer::single_shot(
                rust_platform_windows::screen_capture::CAPTURE_REUSE_TTL
                    + std::time::Duration::from_millis(10),
                move || capture_backend.expire_reuse_frames(),
            );
            if overdue || !runtime.screen_translation.borrow().is_selecting(request_id) {
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=capture result=stale_ignored"
                ));
                return;
            }
            let present_started = Instant::now();
            let terminal = match result {
                Ok(prepared) => {
                    if let Some(inventory) = prepared.inventory {
                        runtime
                            .screen_translation
                            .borrow_mut()
                            .store_inventory(request_id, inventory);
                    }
                    runtime
                        .screen_selection
                        .borrow_mut()
                        .begin_with_capture(request_id, prepared.capture)
                }
                Err(error) => Some(SelectionTerminal::Failed {
                    request_id,
                    error: SelectionFailure::Capture(error),
                }),
            };
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=overlay_present duration_ms={}",
                present_started.elapsed().as_millis()
            ));
            if let Some(terminal) = terminal {
                handle_screen_selection_terminal(terminal, runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenOcrPrepared {
            request_id,
            rect,
            result,
        } => handle_prepared_screen_ocr(request_id, rect, result, runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::OcrWatchdog {
            request_id,
            instance_id,
        } => match runtime
            .workers
            .terminate_stalled_ocr(request_id, instance_id)
        {
            Ok(true) => {
                runtime
                    .screen_translation
                    .borrow_mut()
                    .discard_pending(request_id);
                if let Some(anchor) = runtime.screen_translation.borrow_mut().complete(request_id) {
                    show_screen_translation_outcome(
                        request_id,
                        Some(anchor),
                        ScreenTranslationOutcome::WorkerFailed,
                        runtime,
                    );
                }
                rust_app_core::diagnostics::log_line(&format!(
                    "ocr_worker request={request_id} outcome=failed kind=timeout action=terminated"
                ));
            }
            Ok(false) => {}
            Err(error) => {
                rust_app_core::diagnostics::log_line(&format!(
                    "ocr_worker request={request_id} outcome=failed kind=timeout action=terminate_failed error={error}"
                ));
                Timer::single_shot(std::time::Duration::from_secs(2), move || {
                    dispatch_runtime_event(RuntimeEvent::OcrWatchdog {
                        request_id,
                        instance_id,
                    });
                });
            }
        },
        RuntimeEvent::Speech { instance_id, event } => {
            let compatible_ready = matches!(&event, SpeechWorkerEvent::Ready { protocol_version, .. }
                if *protocol_version == PROTOCOL_VERSION);
            if !runtime.workers.admit_worker_startup_event(
                WorkerKind::Speech,
                instance_id,
                compatible_ready,
            ) {
                return;
            }
            runtime
                .workers
                .observe_speech_model_prepare(instance_id, &event);
            if let SpeechWorkerEvent::MicrophoneSignal {
                session_id,
                silent,
                microphone,
            } = &event
            {
                if *silent {
                    let locale = active_locale(runtime.state.borrow().ui_locale);
                    runtime
                        .microphone_notice
                        .show(*session_id, microphone, locale);
                } else {
                    runtime.microphone_notice.resolve(*session_id);
                }
                return;
            }
            let failure = match &event {
                SpeechWorkerEvent::Failed {
                    session_id: Some(session_id),
                    code,
                    attempts,
                    ..
                } if runtime.state.borrow().indicator_session == Some(*session_id) => {
                    let locale = active_locale(runtime.state.borrow().ui_locale);
                    dictation_notice::failure(code)
                        .map(|failure| failure_in_words(locale, failure, attempts))
                }
                _ => None,
            };
            let allowances_reported =
                matches!(&event, SpeechWorkerEvent::TranscriptionProviders { .. });
            let recording_before = runtime.state.borrow().indicator_session.is_some();
            let backend_failed = matches!(&event, SpeechWorkerEvent::Failed { session_id: None, code, .. }
                if code == "model_prepare");
            handle_speech_event(
                event,
                &runtime.settings,
                &runtime.recording_overlays,
                &runtime.state,
                &runtime.workers,
                &runtime.indicator_animation,
            );
            let recording_lost = backend_failed
                && recording_before
                && runtime.state.borrow().indicator_session.is_none();
            let locale = active_locale(runtime.state.borrow().ui_locale);
            if let Some((reason, remedy)) = failure.or_else(|| {
                recording_lost.then(|| {
                    (
                        localization::text(locale, UiText::DictationModelFailed).to_owned(),
                        Some(dictation_notice::Remedy::Models),
                    )
                })
            }) {
                runtime
                    .dictation_notice
                    .show(UiText::DictationFailed, &reason, remedy, locale);
            }
            if allowances_reported {
                warn_about_allowance(runtime);
            }
        }
        RuntimeEvent::SpeechAudioLevel { instance_id } => {
            let Some(frame) = take_audio_level() else {
                return;
            };
            if !runtime
                .workers
                .is_current_instance(WorkerKind::Speech, frame.instance_id)
                || frame.instance_id != instance_id
            {
                return;
            }
            apply_audio_level(
                frame.session_id,
                frame.peak,
                frame.spectrum,
                &runtime.state,
                &runtime.indicator_animation,
            );
        }
        RuntimeEvent::Translation { instance_id, event } => {
            let compatible_ready = matches!(&event, TranslationWorkerEvent::Ready { protocol_version, .. }
                if *protocol_version == PROTOCOL_VERSION);
            if runtime.workers.admit_worker_startup_event(
                WorkerKind::Translation,
                instance_id,
                compatible_ready,
            ) {
                let download_advanced = runtime
                    .workers
                    .observe_translation_model_prepare(instance_id, &event);
                if download_advanced
                    && let TranslationWorkerEvent::ModelDownloadProgress { catalog_id, .. } = &event
                {
                    runtime
                        .state
                        .borrow_mut()
                        .extend_deferred_translation_wait(catalog_id, Instant::now());
                }
                let handled = runtime.rewrite.handle_translation(&event);
                if handled {
                    // Translations may have waited for the model all the time.
                    let mut state = runtime.state.borrow_mut();
                    for pending in state.pending_translations.values_mut() {
                        pending.started = Instant::now();
                    }
                }
                if !handled {
                    handle_translation_event(event, runtime);
                }
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::Ocr { instance_id, event } => {
            handle_ocr_event(instance_id, event, runtime);
        }
        RuntimeEvent::DismissTranslationPreview(window_handle) => {
            #[cfg(feature = "screen-translation")]
            if let Some(request_id) = retire_screen_result_slot_by_handle(
                &runtime.screen_result_windows,
                window_handle,
                || {
                    let active_host = runtime
                        .active_screen_editor
                        .borrow()
                        .as_ref()
                        .map(|active| active.host_window_handle);
                    if host_editor_should_close(active_host, window_handle) {
                        close_screen_translation_editor(runtime);
                    }
                },
            ) {
                close_screen_translation_request(
                    &runtime.screen_translation,
                    request_id,
                    |cancellation| apply_screen_translation_cancellation(cancellation, runtime),
                );
                return;
            }
            let slot = runtime
                .translation_previews
                .borrow()
                .slot_by_handle(window_handle);
            if let Some(slot) = slot {
                let is_current = {
                    let previews = runtime.translation_previews.borrow();
                    slint_window_handle(previews.current.preview.window()) == Some(window_handle)
                };
                let current_request = is_current
                    .then(|| runtime.translation_previews.borrow().current_request)
                    .flatten();
                if let Some(displayed) = RequestId::parse(slot.preview.get_request_id().as_str()) {
                    let mut app = runtime.state.borrow_mut();
                    if matches!(
                        app.pending_translations
                            .get(&displayed)
                            .map(|pending| pending.origin),
                        Some(TranslationOrigin::Selection {
                            delivery: TranslationDelivery::Preview,
                            ..
                        })
                    ) {
                        // A dismissed card must not return as a detached review.
                        // The worker still records the result if history is enabled.
                        app.pending_translations.remove(&displayed);
                        app.selection_release_gates.remove(&displayed);
                    }
                }
                let request_id = current_request;
                retire_runtime_translation_preview(&slot, "click_away", runtime);
                if let Some(request_id) = request_id {
                    // During a screen-result handoff both slots can own this request.
                    #[cfg(feature = "screen-translation")]
                    runtime
                        .screen_result_windows
                        .borrow_mut()
                        .retire(request_id, "compact_dismissed");
                    close_screen_translation_request(
                        &runtime.screen_translation,
                        request_id,
                        |cancellation| apply_screen_translation_cancellation(cancellation, runtime),
                    );
                }
                if let Some(request_id) = request_id
                    && discard_matching_queued_model_translation(
                        &runtime.state,
                        QueuedModelMatch::Request(request_id),
                    )
                    .is_some()
                {
                    rust_app_core::diagnostics::log_line(&format!(
                        "translation_pipeline request={request_id} stage=required_pack_consent outcome=dismissed"
                    ));
                }
                if is_current {
                    runtime.translation_previews.borrow_mut().current_request = None;
                } else {
                    runtime
                        .translation_previews
                        .borrow_mut()
                        .detached
                        .retain(|candidate| {
                            slint_window_handle(candidate.preview.window()) != Some(window_handle)
                        });
                }
            }
            rust_platform_windows::deactivate_popup_dismiss(window_handle);
        }
        RuntimeEvent::TranslationPreviewPinChanged {
            window_handle,
            pinned,
        } => {
            #[cfg(feature = "screen-translation")]
            if let Some(slot) = runtime
                .screen_result_windows
                .borrow()
                .slot_by_handle(window_handle)
            {
                let request_id = slot.request_id();
                if pinned
                    && !runtime
                        .screen_translation
                        .borrow_mut()
                        .pin_completed(request_id)
                {
                    slot.window.set_pinned(false);
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_result request={request_id} pin=ignored reason=processing"
                    ));
                    return;
                }
                if let Err(error) = pin_screen_result(&slot, pinned) {
                    slot.window.set_pinned(!pinned);
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_result request={request_id} pin=failed error={error}"
                    ));
                }
                return;
            }
            let slot = runtime
                .translation_previews
                .borrow()
                .slot_by_handle(window_handle);
            if let Some(slot) = slot {
                let is_current = {
                    let previews = runtime.translation_previews.borrow();
                    slint_window_handle(previews.current.preview.window()) == Some(window_handle)
                };
                rust_platform_windows::set_popup_pinned(window_handle, pinned);
                if pinned && is_current {
                    // Keep the immutable RefCell borrow out of the match
                    // scrutinee. Rust extends a scrutinee temporary through
                    // the whole match, which would overlap the mutable borrow
                    // used to atomically rotate current -> pinned below.
                    let blur_radius = runtime.translation_previews.borrow().blur_radius;
                    match create_translation_preview_slot(blur_radius) {
                        Ok(replacement) => {
                            if let Err(error) = apply_translation_preview_pin_state(
                                &slot.preview,
                                &slot.presenter,
                                true,
                            ) {
                                rust_app_core::diagnostics::log_line(&format!(
                                    "translation_preview pin_state=failed pinned=true error={error}"
                                ));
                            } else {
                                {
                                    let mut previews = runtime.translation_previews.borrow_mut();
                                    let old = std::mem::replace(
                                        &mut previews.current,
                                        replacement.clone(),
                                    );
                                    previews.current_request = None;
                                    previews.detached.push(old);
                                }
                                precreate_translation_preview(&replacement);
                                rust_app_core::diagnostics::log_line(&format!(
                                    "translation_preview pin=detached hwnd={} detached_count={}",
                                    window_handle,
                                    runtime.translation_previews.borrow().detached.len()
                                ));
                            }
                        }
                        Err(error) => rust_app_core::diagnostics::log_line(&format!(
                            "translation_preview pin=failed stage=create_successor error={error}"
                        )),
                    }
                } else if let Err(error) =
                    apply_translation_preview_pin_state(&slot.preview, &slot.presenter, pinned)
                {
                    rust_app_core::diagnostics::log_line(&format!(
                        "translation_preview pin_state=failed pinned={pinned} error={error}"
                    ));
                }
            }
            rust_app_core::diagnostics::log_line(&format!(
                "translation_preview pin=changed hwnd={window_handle} pinned={pinned}"
            ));
        }
        RuntimeEvent::TranslationPreviewCopyRequested(request_id) => {
            let slot = runtime
                .translation_previews
                .borrow()
                .slot_for_request(request_id);
            if let Some(slot) = slot
                && slot.preview.get_request_id().as_str() == request_id.to_string()
                && slot.preview.get_prepared()
                && !slot.preview.get_processing()
                && slot.preview.get_values_review()
            {
                let text = slot.preview.get_translated_text();
                if !text.is_empty()
                    && let Err(error) = runtime.workers.input.send(&InputHostCommand::CopyText {
                        request_id: RequestId::new(),
                        text: text.to_string(),
                    })
                {
                    rust_app_core::diagnostics::log_line(&format!(
                        "translation_preview copy=failed request={request_id} error={error}"
                    ));
                    set_status_problem(
                        &runtime.settings,
                        state_text(&runtime.state, UiText::WorkerUnavailable),
                    );
                }
            }
        }
        RuntimeEvent::ScrollTranslationPreview {
            window_handle,
            delta,
        } => {
            if let Some(slot) = runtime
                .translation_previews
                .borrow()
                .slot_by_handle(window_handle)
            {
                slot.preview.invoke_scroll_by(delta as f32);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenBlockEditRequested {
            window_handle,
            block_index,
        } => open_screen_translation_editor(window_handle, block_index, runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenViewModeChanged {
            window_handle,
            mode,
        } => reflow_screen_result_view(window_handle, Some(mode), runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenResultDpiChanged { window_handle } => {
            reflow_screen_result_view(window_handle, None, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenTargetLanguageRequested {
            window_handle,
            code,
        } => {
            change_screen_translation_language(window_handle, &code, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenCopyTextRequested { owner, mode, text } => {
            copy_screen_translation(PendingScreenCopy { owner, mode, text }, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenTranslationRetryRequested { window_handle } => {
            retry_screen_translation(window_handle, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenPartialRefresh(request_id) => {
            if runtime
                .screen_translation
                .borrow_mut()
                .take_partial_refresh(request_id)
            {
                refresh_screen_partial(request_id, runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenResultPresented {
            request_id,
            presentation,
            previous_compact,
        } => {
            let presented = runtime
                .screen_result_windows
                .borrow()
                .slot_for_request(request_id)
                .is_some_and(|slot| slot.is_current_presentation(presentation));
            if presented {
                runtime
                    .screen_result_windows
                    .borrow_mut()
                    .finish_handoff(request_id, "replacement_presented");
                retire_terminal_compact_for_screen_result(request_id, previous_compact, runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenResultPresentationFailed {
            request_id,
            anchor,
            error,
            presentation,
            attachment_attempt,
        } => {
            // Delayed failures must still identify the current failed attempt.
            if runtime
                .screen_result_windows
                .borrow()
                .slot_for_request(request_id)
                .is_some_and(|slot| match (presentation, attachment_attempt) {
                    (Some(ticket), _) => slot.is_current_presentation_failure(ticket),
                    (None, Some(attempt)) => slot.is_current_attachment_failure(attempt),
                    (None, None) => false,
                })
            {
                fail_screen_result_presentation(request_id, anchor, &error, runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenSaveFileRequested {
            window_handle,
            kind,
        } => {
            save_screen_translation_file(window_handle, kind, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenTranslatedImagePrepared {
            request_id,
            previous_notice,
            result,
        } => {
            finish_prepare_translated_image(request_id, previous_notice, result, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenDeleteImageRequested { window_handle } => {
            delete_screen_translation_image(window_handle, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenSaveAnswered {
            request_id,
            saving,
            notice,
        } => {
            let slot = runtime
                .screen_result_windows
                .borrow()
                .slot_for_request(request_id);
            if let Some(slot) = slot {
                slot.window.set_screen_saving_file(saving);
                set_screen_action_notice(&slot.window, &notice);
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::StoredScreenshotSaved { request_id, result } => {
            finish_save_screen_translation_file(request_id, result, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::StoredScreenshotDeleted {
            request_id,
            capture_id,
            result,
        } => {
            finish_delete_screen_translation_image(request_id, capture_id, result, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenEditorAction { session_id, action } => {
            let accepted = runtime
                .active_screen_editor
                .borrow()
                .as_ref()
                .is_some_and(|active| active.state.accepts_action(session_id));
            if accepted {
                match action {
                    ScreenEditorAction::Commit
                    | ScreenEditorAction::Split { .. }
                    | ScreenEditorAction::Merge => {
                        edit_screen_translation_document(action, runtime);
                    }
                    ScreenEditorAction::Confirm => save_screen_glossary(false, runtime),
                    ScreenEditorAction::Cancel => close_screen_translation_editor(runtime),
                    ScreenEditorAction::Retry => save_screen_glossary(true, runtime),
                }
            }
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::GlossarySearchRequested(query) => {
            request_glossary_list(query, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::GlossarySaveRequested {
            entry_id,
            source,
            translation,
        } => update_glossary_entry(entry_id, source, translation, runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::GlossaryDeleteRequested(entry_id) => {
            delete_glossary_entry(entry_id, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::GlossaryRetryRequested => retry_glossary_action(runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenshotRetentionChanged(enabled) => {
            update_screenshot_retention(enabled, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::DeleteStoredScreenshots => delete_stored_screenshots(runtime),
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::StoredScreenshotsDeleted(result) => {
            finish_delete_stored_screenshots(result, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::OpenLatestScreenTranslation => {
            open_latest_screen_translation(runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::LatestScreenTranslationLoaded(result) => {
            finish_open_latest_screen_translation(result, runtime);
        }
        #[cfg(feature = "screen-translation")]
        RuntimeEvent::ScreenPixelsExpired { request_id } => {
            invalidate_screen_result_pixels(request_id, runtime);
        }
        RuntimeEvent::ConfirmQueuedModelInstall => {
            confirm_queued_model_install(runtime);
        }
        RuntimeEvent::MediaFileChosen(path) => {
            files_view::start(path, &runtime.settings, &runtime.state, &runtime.workers);
        }
        RuntimeEvent::Update(event) => {
            let busy =
                runtime.rewrite.is_busy() || runtime.screen_translation.borrow().is_working();
            updates_view::handle(
                event,
                &runtime.settings,
                &runtime.tray,
                &runtime.state,
                &runtime.workers,
                busy,
            );
        }
        RuntimeEvent::FileDialog(result) => {
            files_view::dialog_ended(result, &runtime.settings, &runtime.state);
        }
        RuntimeEvent::TranslationModelWaitWatchdog => {
            fail_waiting_for_translation_model(runtime, ModelWaitFailure::Timeout(Instant::now()));
            if !runtime.workers.translation_preparation_in_progress() {
                runtime
                    .state
                    .borrow_mut()
                    .rearm_deferred_translation_if_no_waiters();
            }
        }
        RuntimeEvent::SessionEnd(event) => {
            handle_session_end(event, runtime);
        }
        RuntimeEvent::SettingsSaveFailed => {
            set_status_problem(
                &runtime.settings,
                state_text(&runtime.state, UiText::SettingsSaveFailed),
            );
        }
        RuntimeEvent::WorkerError {
            kind,
            instance_id,
            message,
        } => {
            if !runtime.workers.is_current_instance(kind, instance_id) {
                rust_app_core::diagnostics::log_line(&format!(
                    "worker kind={kind:?} instance={instance_id} event_stream=stale_invalid_data_ignored"
                ));
                return;
            }
            #[cfg(feature = "screen-translation")]
            if kind == WorkerKind::Ocr {
                rust_app_core::diagnostics::log_line(&format!(
                    "ocr_worker instance={instance_id} event_stream=invalid message={message}"
                ));
                return;
            }
            if worker_exit_affects_dictation(kind) {
                let active = runtime.state.borrow_mut().end_active_dictation();
                if let Some(session_id) = active {
                    let _ = runtime
                        .workers
                        .speech
                        .send(&SpeechWorkerCommand::Cancel { session_id });
                }
                runtime.indicator_animation.borrow_mut().stop();
                runtime.recording_overlays.retire_all("worker_error");
                if let Some(session_id) = active {
                    report_lost_dictation(kind, session_id, false, runtime);
                }
            }
            // A worker that has fallen over owes answers it will never send.
            // A key save waiting on one of them would otherwise hold the form
            // open forever with no reason shown.
            // Only the operations this worker owed. A speech worker falling
            // over says nothing about a translation key in flight.
            let owner = match kind {
                WorkerKind::Speech => Some(providers_view::Kind::Speech),
                WorkerKind::Translation => Some(providers_view::Kind::Text),
                #[cfg(feature = "screen-translation")]
                WorkerKind::Ocr => None,
                _ => None,
            };
            if let Some(owner) = owner {
                providers_view::abandon_pending_credentials(
                    &runtime.settings,
                    &runtime.state,
                    owner,
                    "the worker stopped",
                );
            }
            if let Some(settings) = runtime.settings.upgrade() {
                settings.set_runtime_status(state_text(&runtime.state, UiText::WorkerError).into());
            }
            set_status_problem(&runtime.settings, &message);
        }
        RuntimeEvent::WorkerExited {
            kind,
            instance_id,
            exit,
        } => {
            handle_worker_exit(kind, instance_id, exit, runtime);
        }
    }
}

fn retire_runtime_translation_preview(
    slot: &TranslationPreviewSlot,
    reason: &str,
    runtime: &RuntimeUi,
) {
    #[cfg(feature = "screen-translation")]
    if let Some(window_handle) = slint_window_handle(slot.preview.window()) {
        let active_host = runtime
            .active_screen_editor
            .borrow()
            .as_ref()
            .map(|active| active.host_window_handle);
        if host_editor_should_close(active_host, window_handle) {
            close_screen_translation_editor(runtime);
        }
    }
    retire_translation_preview(slot, reason);
}

#[cfg(feature = "screen-translation")]
fn take_terminal_compact_for_screen_result(
    previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    request_id: RequestId,
    previous_compact: Option<RequestId>,
    is_active_work: impl Fn(RequestId) -> bool,
) -> Option<TranslationPreviewSlot> {
    let (slot, current_request) = {
        let previews = previews.borrow();
        (previews.current(), previews.current_request)
    };
    if slot.preview.get_pinned() {
        return None;
    }
    let current = current_request?;
    if current != request_id && (Some(current) != previous_compact || is_active_work(current)) {
        return None;
    }
    previews.borrow_mut().clear_current_request(current);
    Some(slot)
}

#[cfg(feature = "screen-translation")]
fn take_superseded_screen_compact(
    previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    old_screen_request: Option<RequestId>,
    new_request: RequestId,
) -> Option<TranslationPreviewSlot> {
    let old_request = old_screen_request.filter(|old| *old != new_request)?;
    let slot = {
        let mut previews = previews.borrow_mut();
        if previews.current_request != Some(old_request) || previews.current.preview.get_pinned() {
            return None;
        }
        previews.clear_current_request(old_request);
        previews.current()
    };
    coordinator.borrow_mut().close(old_request);
    Some(slot)
}

#[cfg(feature = "screen-translation")]
fn retire_terminal_compact_for_screen_result(
    request_id: RequestId,
    previous_compact: Option<RequestId>,
    runtime: &RuntimeUi,
) {
    let prior_request = runtime.translation_previews.borrow().current_request;
    let slot = take_terminal_compact_for_screen_result(
        &runtime.translation_previews,
        request_id,
        previous_compact,
        |current| {
            runtime
                .state
                .borrow()
                .pending_translations
                .contains_key(&current)
                || runtime
                    .screen_translation
                    .borrow()
                    .is_active_work_request(current)
        },
    );
    if let Some(slot) = slot {
        retire_runtime_translation_preview(&slot, "screen_result_ready", runtime);
        if let Some(prior_request) = prior_request.filter(|prior| *prior != request_id) {
            close_screen_translation_request(
                &runtime.screen_translation,
                prior_request,
                |cancellation| {
                    apply_screen_translation_cancellation(cancellation, runtime);
                },
            );
        }
    }
}

#[cfg(feature = "screen-translation")]
fn cloak_compact_previews_owned(
    previews: &Rc<RefCell<TranslationPreviewRegistry>>,
) -> Result<Vec<overlay_presenter::CaptureExcludedOverlay>, String> {
    previews.borrow().cloak_presented_for_capture()
}

#[cfg(feature = "screen-translation")]
fn open_screen_translation_editor(window_handle: u64, block_index: i32, runtime: &RuntimeUi) {
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle)
    else {
        return;
    };
    if slot.window.get_screen_translating() {
        return;
    }
    let request_id = slot.request_id();
    let snapshot = runtime
        .screen_translation
        .borrow()
        .result_snapshot(request_id);
    let (snapshot, source_language, target_language) = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let message = if error == DocumentError::LanguageDirectionUnavailable {
                UiText::ScreenEditorNeedsLanguage
            } else {
                UiText::ScreenEditorBlockUnavailable
            };
            set_screen_action_notice(&slot.window, state_text(&runtime.state, message));
            return;
        }
    };
    if snapshot.crop.is_none() {
        set_screen_action_notice(
            &slot.window,
            state_text(&runtime.state, UiText::ScreenImageUnavailable),
        );
        return;
    }
    let index = usize::try_from(block_index).ok();
    let Some((index, block)) =
        index.and_then(|index| snapshot.blocks.get(index).map(|block| (index, block)))
    else {
        set_screen_action_notice(
            &slot.window,
            state_text(&runtime.state, UiText::ScreenEditorBlockUnavailable),
        );
        return;
    };
    set_screen_action_notice(&slot.window, "");

    {
        let active = runtime.active_screen_editor.borrow();
        if let Some(active) = active.as_ref() {
            if (active.host_window_handle, active.block_index) == (window_handle, block_index)
                && active.state.key().block_id == block.block_id
            {
                slot.set_selected_block(active.block_index);
                slot.window.set_screen_editor_visible(true);
                return;
            }
            if let Some(host) = runtime
                .screen_result_windows
                .borrow()
                .slot_by_handle(active.host_window_handle)
                && !active.state.can_switch_block(
                    host.window.get_screen_editor_original().as_str(),
                    host.window.get_screen_editor_translation().as_str(),
                )
            {
                host.set_selected_block(active.block_index);
                host.window.set_screen_editor_switch_blocked(true);
                if active.host_window_handle != window_handle {
                    let _ = host
                        .window
                        .window()
                        .with_winit_window(|window| window.focus_window());
                }
                return;
            }
        }
    }
    close_screen_translation_editor(runtime);

    let state = TranslationEditorState::begin(
        EditorDraftKey {
            request_id,
            block_id: block.block_id.clone(),
            revision: snapshot.revision,
        },
        block.source.clone(),
        block.translation.clone(),
    );
    slot.window
        .set_screen_editor_session_id(state.session_id().to_string().into());
    slot.window
        .set_screen_editor_original(block.source.clone().into());
    slot.window
        .set_screen_editor_block_source(block.source.clone().into());
    slot.window
        .set_screen_editor_baseline(block.translation.clone().into());
    slot.window
        .set_screen_editor_translation(block.translation.clone().into());
    slot.window
        .set_screen_editor_context(source_context_label(&snapshot.context).into());
    slot.window.set_screen_editor_direction(
        format!(
            "{} → {}",
            screen_source_language_label(
                source_language,
                !slot.window.get_screen_translating() && snapshot.source_uncertain,
            ),
            target_language.code().to_ascii_uppercase()
        )
        .into(),
    );
    slot.window.set_screen_save_error(false);
    slot.window.set_screen_editor_saving(false);
    slot.window.set_screen_editor_switch_blocked(false);
    let (boundaries, can_merge) = runtime
        .screen_translation
        .borrow()
        .ocr_edit_availability(request_id, &block.block_id);
    let clip = |rect: PhysicalRect| ScreenOcrRowClip {
        x: rect.x,
        y: rect.y,
        width: i32::try_from(rect.width).unwrap_or(i32::MAX),
        height: i32::try_from(rect.height).unwrap_or(i32::MAX),
    };
    slot.window
        .set_screen_editor_split_options(slint::ModelRc::new(slint::VecModel::from(
            boundaries
                .into_iter()
                .map(|boundary| ScreenSplitBoundary {
                    cut_fragment: boundary.cut_fragment as i32,
                    before: clip(boundary.before),
                    after: clip(boundary.after),
                })
                .collect::<Vec<_>>(),
        )));
    slot.window.set_screen_editor_can_merge(can_merge);

    slot.set_selected_block(block_index);
    slot.window.set_screen_editor_visible(true);
    if let Some((x, y)) = screen_result_view::editor_position(&slot.window, index) {
        slot.window.set_screen_editor_panel_x(x);
        slot.window.set_screen_editor_panel_y(y);
    }
    *runtime.active_screen_editor.borrow_mut() = Some(ActiveScreenEditor {
        state,
        source_language,
        target_language,
        context: snapshot.context.clone(),
        host_window_handle: window_handle,
        block_index,
    });
    let _ = slot
        .window
        .window()
        .with_winit_window(|window| window.focus_window());
    slot.window.window().request_redraw();
}

#[cfg(feature = "screen-translation")]
fn save_screen_translation_edit(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    request_id: RequestId,
    block_id: &rust_protocol::ScreenBlockId,
    expected_revision: u64,
    text: String,
) -> Result<u64, DocumentError> {
    coordinator
        .borrow_mut()
        .save_user_edit(request_id, block_id, expected_revision, text)
}

#[cfg(feature = "screen-translation")]
fn expire_screen_translation_pixels(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    now_unix_ms: u64,
    mut on_released: impl FnMut(RequestId),
) -> usize {
    let released = coordinator.borrow_mut().expire_pixels(now_unix_ms);
    let count = released.len();
    for request_id in released {
        on_released(request_id);
    }
    count
}

#[cfg(feature = "screen-translation")]
fn edit_screen_translation_document(action: ScreenEditorAction, runtime: &RuntimeUi) {
    use screen_result::OcrBlockEdit;

    let (window_handle, key, direction, original, block_index) = {
        let active = runtime.active_screen_editor.borrow();
        let Some(active) = active.as_ref() else {
            return;
        };
        (
            active.host_window_handle,
            active.state.key().clone(),
            rust_protocol::ScreenTranslationDirection {
                source_language: active.source_language,
                target_language: active.target_language,
            },
            active.state.source().to_owned(),
            active.block_index,
        )
    };
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle)
    else {
        return;
    };
    let draft_source = slot.window.get_screen_editor_original();
    let draft_translation = slot.window.get_screen_editor_translation();
    let translation_changed = draft_translation != slot.window.get_screen_editor_baseline();
    let source_changed = draft_source.as_str() != original;
    let unavailable = || {
        set_screen_action_notice(
            &slot.window,
            state_text(&runtime.state, UiText::ScreenOcrEditUnavailable),
        )
    };
    let edit = match action {
        ScreenEditorAction::Commit if !source_changed => None,
        ScreenEditorAction::Commit if !translation_changed => {
            Some(OcrBlockEdit::Replace(draft_source.trim().to_owned()))
        }
        ScreenEditorAction::Split {
            cut_fragment,
            confirmed_source,
        } if !translation_changed && confirmed_source == draft_source.as_str() => {
            let Some((first, second)) = screen_result::parse_ocr_split(draft_source.as_str())
            else {
                unavailable();
                return;
            };
            Some(OcrBlockEdit::Split {
                first: first.to_owned(),
                second: second.to_owned(),
                cut_fragment,
            })
        }
        ScreenEditorAction::Merge if !source_changed && !translation_changed => {
            Some(OcrBlockEdit::MergeNext)
        }
        _ => {
            unavailable();
            return;
        }
    };
    if let Some(edit) = edit {
        if slot.window.get_screen_saving_file() {
            return;
        }
        let started = unix_ms();
        let attempt = runtime.screen_translation.borrow_mut().begin_ocr_edit(
            key.request_id,
            key.revision,
            &key.block_id,
            edit,
            started,
        );
        let (request_id, anchor) = match attempt {
            Ok(attempt) => attempt,
            Err(DocumentError::TranslationInProgress) => {
                set_screen_action_notice(
                    &slot.window,
                    state_text(&runtime.state, UiText::ScreenTranslationBusy),
                );
                return;
            }
            Err(_) => {
                unavailable();
                return;
            }
        };
        // Persist the corrected OCR text even if no translated row arrives.
        // The first accepted row can supersede this zero-progress write.
        if let Some(store) = &runtime.screenshot_store
            && let Ok(snapshot) = runtime
                .screen_translation
                .borrow()
                .display_snapshot(request_id)
        {
            runtime
                .screen_snapshot_io
                .persist_checkpoint(Arc::clone(store), (snapshot, Some(direction), 0, None));
        }
        close_screen_translation_editor(runtime);
        start_screen_result_replacement(
            &slot,
            ScreenTranslationRequest {
                request_id,
                anchor,
                request_started_unix_ms: started,
                source_language: Some(direction.source_language),
                target_language: Some(direction.target_language),
            },
            Some(&key.block_id),
            "ocr_edit",
            runtime,
        );
        return;
    }
    if translation_changed {
        let result = save_screen_translation_edit(
            &runtime.screen_translation,
            key.request_id,
            &key.block_id,
            key.revision,
            draft_translation.trim().to_owned(),
        );
        if result.is_err() {
            unavailable();
            return;
        }
        if let Ok(snapshot) = runtime
            .screen_translation
            .borrow()
            .finished_snapshot(key.request_id)
        {
            persist_completed_screen_snapshot(&snapshot, Some(direction), runtime);
        }
    }
    set_screen_action_notice(&slot.window, "");
    close_screen_translation_editor(runtime);
    if translation_changed {
        refresh_screen_result_preview(key.request_id, block_index, runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn save_screen_glossary(retry: bool, runtime: &RuntimeUi) {
    let Some(mut active) = runtime.active_screen_editor.borrow_mut().take() else {
        return;
    };
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(active.host_window_handle)
    else {
        active.state.cancel();
        return;
    };
    let edited = slot
        .window
        .get_screen_editor_translation()
        .trim()
        .to_owned();
    let source_phrase = slot.window.get_screen_editor_original().trim().to_owned();
    slot.window.set_screen_editor_switch_blocked(false);
    if edited.is_empty() || source_phrase.is_empty() {
        slot.window.set_screen_save_error(true);
        slot.window.set_screen_editor_saving(false);
        *runtime.active_screen_editor.borrow_mut() = Some(active);
        return;
    }

    let retry_existing = retry
        && active.state.phase() == EditorPhase::SaveFailed
        && active.state.translation() == edited;
    if !retry_existing {
        active.state.set_translation(edited.clone());
    }
    let Some(operation_id) = (if retry_existing {
        active.state.begin_retry()
    } else {
        active.state.begin_commit()
    }) else {
        *runtime.active_screen_editor.borrow_mut() = Some(active);
        return;
    };

    // The editable phrase is the reusable glossary key. The complete OCR
    // block remains the example so a one-word correction is not detached
    // from the sentence in which the user approved it.
    let example = active.state.source().to_owned();
    let corrected = source_phrase != example || active.state.changed();
    let entry = GlossaryEntryDraft {
        source_phrase,
        approved_translation: active.state.translation().to_owned(),
        source_language: active.source_language,
        target_language: active.target_language,
        example,
        // The words around the block are not part of what the user approved.
        context: SourceContext {
            nearby_text: None,
            ..active.context.clone()
        },
        origin: if corrected {
            GlossaryOrigin::Corrected
        } else {
            GlossaryOrigin::Confirmed
        },
    };
    let command = TranslationWorkerCommand::SaveGlossaryEntry {
        operation_id,
        request_id: active.state.key().request_id,
        block_id: active.state.key().block_id.clone(),
        expected_revision: active.state.key().revision,
        entry,
    };
    slot.window.set_screen_editor_saving(true);
    slot.window.set_screen_save_error(false);
    if let Err(error) = runtime.workers.translation.send(&command) {
        active.state.fail(operation_id, error.to_string(), true);
        slot.window.set_screen_editor_saving(false);
        slot.window.set_screen_save_error(true);
    }
    *runtime.active_screen_editor.borrow_mut() = Some(active);
}

#[cfg(feature = "screen-translation")]
fn close_screen_translation_editor(runtime: &RuntimeUi) {
    let Some(mut active) = runtime.active_screen_editor.borrow_mut().take() else {
        return;
    };
    active.state.cancel();
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(active.host_window_handle);
    if let Some(slot) = slot {
        slot.window.set_screen_editor_session_id("".into());
        slot.window.set_screen_editor_visible(false);
        slot.window.set_screen_editor_saving(false);
        slot.window.set_screen_save_error(false);
        slot.window.set_screen_editor_switch_blocked(false);
    }
}

#[cfg(feature = "screen-translation")]
struct PendingScreenCopy {
    owner: screen_result_window::ScreenCopyOwner,
    mode: screen_result::ScreenCopyMode,
    text: String,
}

#[cfg(feature = "screen-translation")]
fn copy_screen_translation(copy: PendingScreenCopy, runtime: &RuntimeUi) {
    if let Err(error) = submit_screen_copy(
        copy,
        &runtime.screen_result_windows,
        &runtime.state,
        &runtime.workers.input,
    ) {
        set_status_problem(&runtime.settings, &error.to_string());
    }
}

#[cfg(feature = "screen-translation")]
fn submit_screen_copy(
    copy: PendingScreenCopy,
    windows: &RefCell<ScreenResultWindowRegistry>,
    state: &RefCell<AppState>,
    input: &JsonWriter,
) -> Result<(), SendError> {
    let Some(slot) = copy.owner.current_slot(&windows.borrow()) else {
        return Ok(());
    };
    if slot.window.get_screen_copy_pending() {
        return Ok(());
    }
    let copy_request = RequestId::new();
    slot.clear_copy_confirmation();
    slot.window.set_screen_copy_failed(false);
    if let Err(error) = input.send(&InputHostCommand::CopyText {
        request_id: copy_request,
        text: copy.text.clone(),
    }) {
        slot.window.set_screen_copy_failed(true);
        return Err(error);
    }
    slot.window.set_screen_copy_pending(true);
    state
        .borrow_mut()
        .screen_copy_requests
        .insert(copy_request, copy);
    Ok(())
}

#[cfg(feature = "screen-translation")]
fn finish_screen_copy(
    copy_request: RequestId,
    copied: bool,
    windows: &RefCell<ScreenResultWindowRegistry>,
    state: &RefCell<AppState>,
) {
    let pending = state
        .borrow_mut()
        .screen_copy_requests
        .remove(&copy_request);
    if let Some(PendingScreenCopy { owner, mode, text }) = pending
        && let Some(slot) = owner.current_slot(&windows.borrow())
    {
        slot.window.set_screen_copy_pending(false);
        slot.window.set_screen_copy_failed(!copied);
        if copied {
            slot.confirm_copy(mode, text);
        }
    }
}

#[cfg(feature = "screen-translation")]
fn save_screen_translation_file(
    window_handle: u64,
    kind: screen_image_export::ScreenImageExportKind,
    runtime: &RuntimeUi,
) {
    use screen_image_export::{
        ImageProjection, ScreenImageExportKind, render_translated_frame_if_visible,
    };

    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle)
    else {
        return;
    };
    let translated = kind == ScreenImageExportKind::Translated;
    if slot.window.get_screen_saving_file()
        || translated
            && (slot.window.get_screen_translating()
                || !slot.window.get_screen_can_save_translated())
    {
        return;
    }
    let request_id = slot.request_id();
    let snapshot = {
        let coordinator = runtime.screen_translation.borrow();
        if translated {
            coordinator.finished_snapshot(request_id)
        } else {
            coordinator.display_snapshot(request_id)
        }
    };
    let Ok(snapshot) = snapshot else {
        set_screen_action_notice(
            &slot.window,
            state_text(&runtime.state, UiText::ScreenImageUnavailable),
        );
        return;
    };
    let Some(crop) = snapshot.crop.as_ref().map(Arc::clone) else {
        set_screen_action_notice(
            &slot.window,
            state_text(&runtime.state, UiText::ScreenImageUnavailable),
        );
        return;
    };
    let previous_notice = slot.window.get_screen_action_notice().to_string();
    if !translated {
        slot.window.set_screen_saving_file(true);
        save_screen_png(&slot, previous_notice, crop, None, runtime);
        return;
    }
    let displayed_projection = if slot.window.get_screen_view_mode() == 3 {
        match ImageProjection::from_window(&slot.window) {
            Ok(projection) => Some(projection),
            Err(error) => {
                finish_save_screen_translation_file(request_id, Err(error), runtime);
                return;
            }
        }
    } else {
        None
    };
    // In ORIG/DUAL the text can be ready without fitting anywhere on the image.
    // Determine actual coverage off the UI thread before asking for a filename.
    slot.window.set_screen_saving_file(true);
    set_screen_action_notice(
        &slot.window,
        state_text(&runtime.state, UiText::ScreenTranslatedImagePreparing),
    );
    if let Err(error) = std::thread::Builder::new()
        .name("screen-snapshot-render".to_owned())
        .spawn(move || {
            let result = render_translated_frame_if_visible(&snapshot, displayed_projection);
            dispatch_runtime_event(RuntimeEvent::ScreenTranslatedImagePrepared {
                request_id,
                previous_notice,
                result,
            });
        })
    {
        finish_save_screen_translation_file(request_id, Err(error.to_string()), runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn finish_prepare_translated_image(
    request_id: RequestId,
    previous_notice: String,
    result: Result<Option<screen_image_export::TranslatedImage>, String>,
    runtime: &RuntimeUi,
) {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id);
    let Some(slot) = slot else {
        return;
    };
    match result {
        Ok(Some(image)) => save_screen_png(
            &slot,
            previous_notice,
            Arc::new(image.frame),
            Some(image.coverage),
            runtime,
        ),
        Ok(None) => {
            slot.window.set_screen_saving_file(false);
            set_screen_action_notice(
                &slot.window,
                state_text(&runtime.state, UiText::ScreenTranslatedImageNoLabels),
            );
        }
        Err(error) => finish_save_screen_translation_file(request_id, Err(error), runtime),
    }
}

/// Asks where the PNG goes and writes it. The window counts as saving from the
/// question on, so it is not reused and does not ask twice.
#[cfg(feature = "screen-translation")]
fn save_screen_png(
    slot: &screen_result_window::ScreenResultWindowSlot,
    previous_notice: String,
    frame: Arc<rust_platform_windows::screen_capture::RgbaFrame>,
    coverage: Option<screen_image_export::OverlayCoverage>,
    runtime: &RuntimeUi,
) {
    use screen_image_export::ScreenImageExportKind;

    let request_id = slot.request_id();
    let (kind, status) = if coverage.is_some() {
        (
            ScreenImageExportKind::Translated,
            UiText::ScreenTranslatedImageSaving,
        )
    } else {
        (ScreenImageExportKind::Original, UiText::ScreenImageSaving)
    };
    let saving = state_text(&runtime.state, status).to_owned();
    let suggested_name = format!("sayflex-screen-{request_id}-{}.png", kind.file_suffix());
    let opened = rust_platform_windows::save_file_dialog(
        Some(slot.handle()),
        &suggested_name,
        ("PNG", "png"),
        move |choice| {
            let result = match choice {
                Ok(Some(destination)) => {
                    dispatch_runtime_event(RuntimeEvent::ScreenSaveAnswered {
                        request_id,
                        saving: true,
                        notice: saving,
                    });
                    save_frame_permanent(&frame, &destination).map_err(|error| error.to_string())
                }
                Ok(None) => {
                    dispatch_runtime_event(RuntimeEvent::ScreenSaveAnswered {
                        request_id,
                        saving: false,
                        notice: previous_notice,
                    });
                    return;
                }
                Err(error) => Err(error.to_string()),
            };
            dispatch_runtime_event(RuntimeEvent::StoredScreenshotSaved {
                request_id,
                result: result.map(|()| coverage),
            });
        },
    );
    if let Err(error) = opened {
        finish_save_screen_translation_file(request_id, Err(error.to_string()), runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn set_screen_action_notice(window: &ScreenTranslationWindow, text: &str) {
    window.set_screen_file_save_failed(false);
    if window.get_screen_action_notice().as_str() != text {
        window.invoke_screen_keep_scroll_at_notice_change();
        window.set_screen_action_notice(text.into());
    }
}

#[cfg(feature = "screen-translation")]
fn set_screen_file_save_failure(window: &ScreenTranslationWindow, text: &str) {
    set_screen_action_notice(window, text);
    window.set_screen_file_save_failed(true);
}

#[cfg(feature = "screen-translation")]
fn finish_save_screen_translation_file(
    request_id: RequestId,
    result: Result<Option<screen_image_export::OverlayCoverage>, String>,
    runtime: &RuntimeUi,
) {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id);
    if let Some(slot) = slot {
        slot.window.set_screen_saving_file(false);
        match result {
            Ok(Some(coverage)) => {
                let notice = state_text(&runtime.state, UiText::ScreenTranslatedImageSaved)
                    .replace("{applied}", &coverage.applied.to_string())
                    .replace("{total}", &coverage.total.to_string());
                set_screen_action_notice(&slot.window, &notice);
            }
            Ok(None) => set_screen_action_notice(
                &slot.window,
                state_text(&runtime.state, UiText::ScreenImageSaved),
            ),
            Err(_) => set_screen_file_save_failure(
                &slot.window,
                state_text(&runtime.state, UiText::ScreenImageSaveFailed),
            ),
        }
    } else if let Err(error) = result {
        set_status_problem(&runtime.settings, &error);
    }
}

#[cfg(feature = "screen-translation")]
fn delete_screen_translation_image(window_handle: u64, runtime: &RuntimeUi) {
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle)
    else {
        return;
    };
    if slot.window.get_screen_translating() {
        return;
    }
    let request_id = slot.request_id();
    let Some(capture_id) = runtime.screen_translation.borrow().capture_id(request_id) else {
        return;
    };
    let Some(store) = runtime.screenshot_store.as_ref().map(Arc::clone) else {
        finish_delete_screen_translation_image(request_id, capture_id, Ok(()), runtime);
        return;
    };
    if let Err(error) = std::thread::Builder::new()
        .name("screen-snapshot-delete".to_owned())
        .spawn(move || {
            dispatch_runtime_event(RuntimeEvent::StoredScreenshotDeleted {
                request_id,
                capture_id,
                result: store
                    .delete_now(capture_id)
                    .map_err(|error| error.to_string()),
            });
        })
    {
        finish_delete_screen_translation_image(
            request_id,
            capture_id,
            Err(error.to_string()),
            runtime,
        );
    }
}

#[cfg(feature = "screen-translation")]
fn finish_delete_screen_translation_image(
    request_id: RequestId,
    capture_id: RequestId,
    result: Result<(), String>,
    runtime: &RuntimeUi,
) {
    if let Err(error) = result {
        if let Some(slot) = runtime
            .screen_result_windows
            .borrow()
            .slot_for_request(request_id)
        {
            set_screen_action_notice(
                &slot.window,
                state_text(&runtime.state, UiText::ScreenImageDeleteFailed),
            );
        } else {
            set_status_problem(&runtime.settings, &error);
        }
        return;
    }
    invalidate_screen_result_pixels(capture_id, runtime);
}

#[cfg(feature = "screen-translation")]
fn open_latest_screen_translation(runtime: &RuntimeUi) {
    let Some(store) = runtime.screenshot_store.as_ref().map(Arc::clone) else {
        finish_open_latest_screen_translation(Ok(None), runtime);
        return;
    };
    if let Err(error) = runtime.screen_snapshot_io.open_latest(store, |result| {
        dispatch_runtime_event(RuntimeEvent::LatestScreenTranslationLoaded(result));
    }) {
        set_status_problem(&runtime.settings, &error.to_string());
    }
}

#[cfg(feature = "screen-translation")]
fn finish_open_latest_screen_translation(
    result: Result<Option<RestoredScreenTranslation>, ScreenshotStoreError>,
    runtime: &RuntimeUi,
) {
    let now = unix_ms();
    let store = runtime.screenshot_store.as_deref();
    let was_deleted = |capture_id| store.is_some_and(|store| store.was_deleted(capture_id));
    let live = runtime
        .screen_translation
        .borrow()
        .latest_live_capture(now, was_deleted);
    let newest = match (result, live) {
        (Ok(stored), Some((request_id, key)))
            if stored
                .as_ref()
                .is_none_or(|stored| key >= stored.document.capture_order()) =>
        {
            Some(request_id)
        }
        (
            Err(ScreenshotStoreError::MissingImage {
                request_id,
                expires_unix_ms,
                ..
            }),
            _,
        ) if expires_unix_ms <= now || was_deleted(request_id) => {
            // Retention or deletion can take effect between the read and this UI event.
            open_latest_screen_translation(runtime);
            return;
        }
        (
            Err(ScreenshotStoreError::MissingImage {
                request_id,
                created_unix_ms,
                ..
            }),
            Some((live_request, key)),
        ) if key >= (created_unix_ms, request_id.to_string()) => Some(live_request),
        (Ok(Some(stored)), _)
            if stored.document.has_pixels_at(now) && !was_deleted(stored.document.capture_id()) =>
        {
            Some(
                runtime
                    .screen_translation
                    .borrow_mut()
                    .restore_archived_document(stored),
            )
        }
        (Ok(Some(_)), _) => {
            open_latest_screen_translation(runtime);
            return;
        }
        (Err(ScreenshotStoreError::MissingImage { .. }), _) => {
            set_status_problem(
                &runtime.settings,
                state_text(&runtime.state, UiText::ScreenImageUnavailable),
            );
            return;
        }
        (Err(error), _) => {
            set_status_problem(&runtime.settings, &error.to_string());
            return;
        }
        _ => None,
    };
    let Some(request_id) = newest else {
        set_indicator_status(
            &runtime.settings,
            state_text(&runtime.state, UiText::NothingKeptYet),
        );
        return;
    };
    let window_exists = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id)
        .is_some();
    if !window_exists {
        let (snapshot, translating) = {
            let coordinator = runtime.screen_translation.borrow();
            (
                coordinator.display_snapshot(request_id),
                coordinator.is_active_work_request(request_id),
            )
        };
        let Ok(snapshot) = snapshot else {
            set_status_problem(
                &runtime.settings,
                state_text(&runtime.state, UiText::ScreenTranslationRestoreFailed),
            );
            return;
        };
        show_screen_image_result(
            request_id,
            snapshot.crop_rect,
            &snapshot,
            translating,
            runtime,
        );
    }
    if let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id)
    {
        let _ = slot.window.window().show();
        let _ = slot
            .window
            .window()
            .with_winit_window(|window| window.focus_window());
        slot.window.window().request_redraw();
    }
}

#[cfg(feature = "screen-translation")]
fn invalidate_screen_result_pixels(request_id: RequestId, runtime: &RuntimeUi) {
    runtime
        .screen_result_windows
        .borrow_mut()
        .expire_predecessor_pixels(request_id);
    let (request_id, cancellation) = runtime
        .screen_translation
        .borrow_mut()
        .invalidate_capture_pixels(request_id);
    let editor_request = runtime
        .active_screen_editor
        .borrow()
        .as_ref()
        .map(|active| active.state.key().request_id);
    if editor_request == Some(request_id) {
        close_screen_translation_editor(runtime);
    }
    runtime
        .screen_result_windows
        .borrow_mut()
        .retire(request_id, "pixels_expired");
    if let Some(cancellation) = cancellation {
        apply_screen_translation_cancellation(cancellation, runtime);
        if let Some(slot) = take_terminal_compact_for_screen_result(
            &runtime.translation_previews,
            request_id,
            None,
            |_| false,
        ) {
            retire_runtime_translation_preview(&slot, "pixels_expired", runtime);
        }
    }
}

#[cfg(feature = "screen-translation")]
fn refresh_screen_result_preview(request_id: RequestId, selected_block: i32, runtime: &RuntimeUi) {
    let Ok((snapshot, _, _)) = runtime
        .screen_translation
        .borrow()
        .result_snapshot(request_id)
    else {
        return;
    };
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id)
    else {
        return;
    };
    let mode = slot.window.get_screen_view_mode();
    let editor_visible = slot.window.get_screen_editor_visible();
    if let Err(error) = slot.apply_snapshot(&snapshot) {
        rust_app_core::diagnostics::log_line(&format!(
            "screen_translation request={request_id} stage=result_refresh result=failed error={error}"
        ));
        return;
    }
    slot.window
        .set_screen_view_mode(screen_result_view::visible_ui_mode(
            mode,
            snapshot.crop.is_some(),
        ));
    slot.set_selected_block(selected_block);
    slot.window
        .set_screen_editor_visible(screen_result_view::preserve_editor_on_snapshot_refresh(
            editor_visible,
            snapshot.crop.is_some(),
        ));
    slot.window.window().request_redraw();
}

#[cfg(feature = "screen-translation")]
fn reflow_screen_result_view(window_handle: u64, requested_mode: Option<i32>, runtime: &RuntimeUi) {
    let Some(slot) = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle)
    else {
        return;
    };
    let request_id = slot.request_id();
    let Ok(snapshot) = runtime
        .screen_translation
        .borrow()
        .display_snapshot(request_id)
    else {
        return;
    };
    let selected_block = slot.window.get_screen_selected_block();
    let editor_visible = slot.window.get_screen_editor_visible();
    if let Some(mode) = requested_mode {
        slot.window
            .set_screen_view_mode(screen_result_view::visible_ui_mode(
                mode,
                snapshot.crop.is_some(),
            ));
    }
    if let Err(error) = slot.apply_snapshot(&snapshot) {
        rust_app_core::diagnostics::log_line(&format!(
            "screen_translation request={request_id} stage=view_reflow result=failed error={error}"
        ));
        return;
    }
    slot.set_selected_block(selected_block);
    slot.window
        .set_screen_editor_visible(screen_result_view::preserve_editor_on_snapshot_refresh(
            editor_visible,
            snapshot.crop.is_some(),
        ));
    if editor_visible
        && selected_block >= 0
        && let Some((x, y)) =
            screen_result_view::editor_position(&slot.window, selected_block as usize)
    {
        slot.window.set_screen_editor_panel_x(x);
        slot.window.set_screen_editor_panel_y(y);
    }
    slot.window.window().request_redraw();
}

#[cfg(feature = "screen-translation")]
fn source_context_label(context: &SourceContext) -> String {
    let mut parts = Vec::new();
    for value in [
        context.domain.as_deref(),
        context.application_id.as_deref(),
        context.document_name.as_deref(),
        context.window_title.as_deref(),
        context.site_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let value = value.trim();
        if !value.is_empty() && !parts.contains(&value) {
            parts.push(value);
        }
        if parts.len() == 2 {
            break;
        }
    }
    parts.join(" · ")
}

fn handle_session_end(event: rust_platform_windows::SessionEndEvent, runtime: &RuntimeUi) {
    match event {
        rust_platform_windows::SessionEndEvent::Query => {
            runtime.workers.begin_session_end();
        }
        rust_platform_windows::SessionEndEvent::Confirmed => {
            rust_app_core::diagnostics::log_line(
                "desktop lifecycle=exit_requested reason=session_end_confirmed",
            );
            runtime.workers.confirm_session_end();
            #[cfg(feature = "screen-translation")]
            runtime
                .screen_result_windows
                .borrow_mut()
                .retire_all("session_end");
            let _ = slint::quit_event_loop();
        }
        rust_platform_windows::SessionEndEvent::Cancelled => {
            let deferred = runtime.workers.cancel_session_end();
            for worker_exit in deferred {
                handle_worker_exit(
                    worker_exit.kind,
                    worker_exit.instance_id,
                    worker_exit.exit,
                    runtime,
                );
            }
        }
    }
}

/// Applies the translation worker's report of what is resident.
///
/// With keep-warm off the worker loads the model for each request and drops it
/// afterwards, so "not loaded" is its resting state, not a reason to refuse
/// the next translation: the model loads on demand.
fn apply_local_translation_model_state(
    app: &mut AppState,
    catalog_id: Option<String>,
    loaded: bool,
) {
    app.translation_loaded_model_id = loaded.then_some(catalog_id).flatten();
    let loads_on_demand = !app.translation_keep_warm
        && app.translation_worker_ready
        && !app.translation_prepare_deferred;
    app.translation_ready = (loaded || loads_on_demand) && app.local_translation_enabled();
    app.translation_unloading = false;
    if loaded || !app.local_translation_enabled() {
        app.translation_reload_on_next_use = false;
        app.translation_prepare_deferred = false;
    }
}

fn apply_translation_residency(
    app: &mut AppState,
    catalog_id: Option<String>,
    loaded: bool,
    idle_release: bool,
    compact_pivot_loaded: Option<bool>,
) {
    if let Some(pivot_loaded) = compact_pivot_loaded {
        app.translation_compact_pivot_loaded = pivot_loaded;
    } else if idle_release && !loaded {
        apply_idle_translation_release(app, catalog_id);
    } else {
        apply_local_translation_model_state(app, catalog_id, loaded);
    }
}

/// An idle release for an old model can arrive during a selection change.
fn apply_idle_translation_release(app: &mut AppState, catalog_id: Option<String>) {
    if catalog_id.is_none() || catalog_id != app.translation_loaded_model_id {
        return;
    }
    if catalog_id == app.selected_translation_model_id
        && app.translation_ready
        && !app.translation_unloading
    {
        apply_local_translation_model_state(app, catalog_id, false);
        app.translation_reload_on_next_use =
            app.translation_worker_ready && app.local_translation_enabled();
    } else {
        app.translation_loaded_model_id = None;
    }
}

/// Which worker answered a "Clear history" request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryOwner {
    Speech,
    Translation,
}

/// Each worker owns one history file. "History cleared" may only be said once
/// both have answered and neither failed; a worker that could not remove its
/// file keeps its entries and says why.
#[derive(Debug, Default)]
struct HistoryClear {
    /// `None` while waiting; `Some(None)` cleared; `Some(Some(error))` failed.
    speech: Option<Option<String>>,
    translation: Option<Option<String>>,
}

impl HistoryClear {
    fn answer(&mut self, owner: HistoryOwner, error: Option<String>) {
        let slot = match owner {
            HistoryOwner::Speech => &mut self.speech,
            HistoryOwner::Translation => &mut self.translation,
        };
        if slot.is_none() {
            *slot = Some(error);
        }
    }

    fn is_waiting_for(&self, owner: HistoryOwner) -> bool {
        match owner {
            HistoryOwner::Speech => self.speech.is_none(),
            HistoryOwner::Translation => self.translation.is_none(),
        }
    }

    /// `None` while an answer is outstanding; otherwise the joined failures.
    fn outcome(&self) -> Option<Result<(), String>> {
        let (Some(speech), Some(translation)) = (&self.speech, &self.translation) else {
            return None;
        };
        let failures = [speech, translation]
            .into_iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        Some(if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        })
    }
}

/// Records one worker's answer and, once both have answered, tells the user
/// what actually happened.
fn record_history_clear_answer(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    owner: HistoryOwner,
    error: Option<String>,
) {
    let outcome = {
        let mut state = state.borrow_mut();
        let Some(progress) = state.history_clear.as_mut() else {
            return;
        };
        let speech_cleared =
            owner == HistoryOwner::Speech && error.is_none() && progress.is_waiting_for(owner);
        progress.answer(owner, error);
        let outcome = progress.outcome();
        // Each acknowledgement owns its data. A later translation failure
        // must not retain deleted speech, or erase a newer speech completion.
        if speech_cleared {
            state.registry.clear_completed_history();
            state.transcripts.clear();
            state.latest_history_session = None;
            state.history_loaded = true;
            state.pending_insert_last = None;
        }
        if outcome.is_some() {
            state.history_clear = None;
        }
        outcome
    };
    sync_history(settings, state);
    let Some(outcome) = outcome else { return };
    match outcome {
        Ok(()) => set_indicator_status(settings, state_text(state, UiText::HistoryCleared)),
        Err(error) => {
            rust_app_core::diagnostics::log_line("history clear result=failed");
            set_status_problem(
                settings,
                &state_message(state, UiText::CouldNotClearHistory, &[("error", &error)]),
            );
        }
    }
}

/// Whether a worker's exit ends the dictation in progress.
const fn worker_exit_affects_dictation(kind: WorkerKind) -> bool {
    matches!(kind, WorkerKind::Input | WorkerKind::Speech)
}

fn fail_waiting_for_translation_model(runtime: &RuntimeUi, failure: ModelWaitFailure) -> bool {
    let (selection, translator) = {
        let mut state = runtime.state.borrow_mut();
        (
            state.take_failed_selection_wait(failure),
            state.take_failed_translator_wait(failure),
        )
    };
    #[cfg(feature = "screen-translation")]
    let screen = runtime.state.borrow_mut().take_failed_screen_wait(failure);
    let (status, reason) = failure.feedback();
    let message = state_text(&runtime.state, status);
    if let Some(request) = selection.as_ref() {
        set_status_problem(&runtime.settings, message);
        show_selection_translation_preview(
            request.request_id,
            request.target,
            &request.text,
            message,
            &runtime.translation_previews,
            true,
        );
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={} stage=failed kind={reason}",
            request.request_id
        ));
    }
    if let Some(queued) = translator {
        fail_orphaned_translation(queued.request_id, queued.pending, failure, runtime);
    }

    #[cfg(feature = "screen-translation")]
    if let Some(request) = screen {
        let request_id = request.request_id;
        let active = runtime
            .screen_translation
            .borrow()
            .is_active_work_request(request_id);
        if active {
            runtime.screen_translation.borrow_mut().complete(request_id);
            show_screen_translation_error(request_id, request.anchor, message, runtime);
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=failed kind={reason}"
            ));
            return true;
        }
    }
    selection.is_some()
}

/// Ends a translation request whose worker cannot answer.
fn fail_orphaned_translation(
    request_id: RequestId,
    pending: PendingTranslation,
    failure: ModelWaitFailure,
    runtime: &RuntimeUi,
) {
    runtime
        .state
        .borrow_mut()
        .selection_release_gates
        .remove(&request_id);
    let (status, reason) = failure.feedback();
    let message = state_text(&runtime.state, status);
    match pending.origin {
        TranslationOrigin::Translator => {
            if let Some(translator) = runtime.translator.upgrade() {
                translator.set_processing(false);
                translator.set_presentation_state(4);
                translator.set_notice_headline(message.into());
                translator.set_notice_detail("".into());
                translator.set_status_text(message.into());
            }
        }
        TranslationOrigin::Selection { target, .. } => {
            if runtime
                .translation_previews
                .borrow()
                .slot_for_request(request_id)
                .is_none()
            {
                runtime
                    .translation_previews
                    .borrow_mut()
                    .reserve_current(request_id);
            }
            show_selection_translation_preview(
                request_id,
                target,
                &pending.source_text,
                message,
                &runtime.translation_previews,
                true,
            );
        }
        // Screen requests are ended by the screen coordinator above.
        TranslationOrigin::ScreenRegion { .. } => {}
    }
    rust_app_core::diagnostics::log_line(&format!(
        "translation_pipeline request={request_id} stage=failed kind={reason}"
    ));
}

/// The translator window shows one request at a time. A new submission
/// replaces whatever it was still waiting for: the older request leaves the
/// pending table, so its late cancel, failure or result cannot reset the
/// window while the new one runs.
fn supersede_translator_requests(state: &mut AppState) -> Vec<RequestId> {
    let superseded = state
        .pending_translations
        .iter()
        .filter(|(_, pending)| matches!(pending.origin, TranslationOrigin::Translator))
        .map(|(request_id, _)| *request_id)
        .collect::<Vec<_>>();
    for request_id in &superseded {
        state.pending_translations.remove(request_id);
    }
    superseded
}

fn handle_worker_exit(
    kind: WorkerKind,
    instance_id: u64,
    exit: rust_platform_windows::ProcessExit,
    runtime: &RuntimeUi,
) {
    if !runtime.workers.is_current_instance(kind, instance_id) {
        rust_app_core::diagnostics::log_line(&format!(
            "worker kind={kind:?} instance={instance_id} exit=stale"
        ));
        return;
    }
    let exit_code = exit
        .exit_code
        .map_or_else(|| "unknown".to_owned(), |code| format!("0x{code:08X}"));
    rust_app_core::diagnostics::log_line(&format!(
        "worker kind={kind:?} instance={instance_id} exit_code={exit_code} uptime_ms={}",
        exit.uptime.as_millis()
    ));
    runtime.rewrite.worker_exited(kind);

    #[cfg(feature = "screen-translation")]
    if kind == WorkerKind::Ocr {
        if let Some(request_id) = runtime.workers.abandon_active_ocr_request(instance_id) {
            runtime
                .screen_translation
                .borrow_mut()
                .discard_pending(request_id);
            if let Some(anchor) = runtime.screen_translation.borrow_mut().complete(request_id) {
                show_screen_translation_outcome(
                    request_id,
                    Some(anchor),
                    ScreenTranslationOutcome::WorkerFailed,
                    runtime,
                );
            }
            rust_app_core::diagnostics::log_line(&format!(
                "ocr_worker request={request_id} outcome=failed kind=engine source=worker_exit replay=false"
            ));
        }
        match runtime.workers.recover(kind, instance_id, exit) {
            Ok(WorkerRecovery::Restarted) => {
                rust_app_core::diagnostics::log_line(
                    "ocr_worker recovery=restarted pending_request=not_replayed",
                );
            }
            Ok(WorkerRecovery::Deferred | WorkerRecovery::Stopping | WorkerRecovery::Stale) => {}
            Err(error) => {
                runtime.workers.forget_ocr(instance_id);
                rust_app_core::diagnostics::log_line(&format!(
                    "ocr_worker recovery=failed next=on_demand error={error}"
                ));
            }
        }
        return;
    }

    // Only the input host and the speech worker take part in a dictation.
    // The translation worker never does — even translate-to-English is the
    // speech model's own task — so its exit must leave a recording, its
    // overlay and the healthy speech worker alone.
    let affects_dictation = worker_exit_affects_dictation(kind);
    let defer_translation_prepare = kind == WorkerKind::Translation
        && (runtime.workers.translation_prepare_interrupted(instance_id)
            || runtime.state.borrow().translation_prepare_deferred);
    let failed_model_wait = kind == WorkerKind::Translation
        && fail_waiting_for_translation_model(runtime, ModelWaitFailure::WorkerExit);

    #[cfg(feature = "screen-translation")]
    let failed_screen_translation = (kind == WorkerKind::Translation)
        .then(|| {
            runtime
                .screen_translation
                .borrow()
                .active_translation_source()
        })
        .flatten();
    #[cfg(not(feature = "screen-translation"))]
    let failed_screen_translation: Option<(RequestId, PhysicalRect, String)> = None;

    let lost_download = {
        let state = runtime.state.borrow();
        match kind {
            WorkerKind::Speech => state
                .models
                .iter()
                .any(|model| state.downloads.contains_key(&model.catalog_id)),
            WorkerKind::Translation => state.translation_model_is_downloading(),
            _ => false,
        }
    };
    // SayFlex itself ends the process when the microphone does not answer.
    let microphone_hung = kind == WorkerKind::Speech && {
        let state = runtime.state.borrow();
        state.stalled_speech_capture(Instant::now()).is_some()
            // Otherwise the model may be what does not answer.
            && !state
                .release_started
                .keys()
                .any(|id| state.registry.phase(*id) == Some(SessionPhase::Processing))
    };
    let (active_session, orphaned_translations) = {
        let mut state = runtime.state.borrow_mut();
        let mut orphaned = Vec::new();
        match kind {
            WorkerKind::Input => state.input_ready = false,
            WorkerKind::Speech => state.forget_speech_worker(),
            WorkerKind::Translation => {
                state.translation_worker_ready = false;
                state.translation_ready = false;
                state.translation_loaded_model_id = None;
                state.translation_compact_pivot_loaded = false;
                state.translation_reload_on_next_use = false;
                state.translation_prepare_deferred = false;
                if let Some((_, catalog_id)) = state.translation_preparation_download.take() {
                    state.downloads.remove(&catalog_id);
                }
                state.translation_unloading = false;
                let AppState {
                    translation_models,
                    downloads,
                    removing_models,
                    ..
                } = &mut *state;
                for model in translation_models {
                    downloads.remove(&model.catalog_id);
                    removing_models.remove(&model.catalog_id);
                }
                orphaned = state.pending_translations.drain().collect::<Vec<_>>();
            }
            #[cfg(feature = "screen-translation")]
            WorkerKind::Ocr => {}
        }
        let active = if affects_dictation {
            state.end_active_dictation()
        } else {
            None
        };
        (active, orphaned)
    };
    match kind {
        WorkerKind::Translation => {
            rewriting_view::abandon_models(&runtime.settings, &runtime.state);
            sync_translation_models(&runtime.settings, &runtime.state);
        }
        WorkerKind::Speech => {
            sync_models(&runtime.settings, &runtime.state);
            files_view::sync_all(&runtime.settings, &runtime.state);
        }
        _ => {}
    }
    let history_owner = match kind {
        WorkerKind::Speech => Some(HistoryOwner::Speech),
        WorkerKind::Translation => Some(HistoryOwner::Translation),
        _ => None,
    };
    if let Some(owner) = history_owner
        && runtime
            .state
            .borrow()
            .history_clear
            .as_ref()
            .is_some_and(|progress| progress.is_waiting_for(owner))
    {
        record_history_clear_answer(
            &runtime.settings,
            &runtime.state,
            owner,
            Some("the worker stopped before confirming".to_owned()),
        );
    }
    // Requests the dead worker can no longer answer end visibly instead of
    // leaving the translator busy or a selection card waiting forever.
    for (request_id, pending) in orphaned_translations {
        fail_orphaned_translation(request_id, pending, ModelWaitFailure::WorkerExit, runtime);
    }
    if kind == WorkerKind::Input {
        settings_view::fail_translator_copy_on_worker_exit(
            runtime.translator.upgrade().as_ref(),
            &runtime.state,
        );
        #[cfg(feature = "screen-translation")]
        {
            let copies = runtime
                .state
                .borrow()
                .screen_copy_requests
                .keys()
                .copied()
                .collect::<Vec<_>>();
            for request_id in copies {
                finish_screen_copy(
                    request_id,
                    false,
                    &runtime.screen_result_windows,
                    &runtime.state,
                );
            }
        }
    }
    #[cfg(feature = "screen-translation")]
    if kind == WorkerKind::Translation {
        let editor_host = runtime
            .active_screen_editor
            .borrow_mut()
            .as_mut()
            .and_then(|active| {
                active
                    .state
                    .fail_pending_save(state_text(&runtime.state, UiText::WorkerUnavailable).into())
                    .then_some(active.host_window_handle)
            });
        if let Some(host) = editor_host
            && let Some(slot) = runtime.screen_result_windows.borrow().slot_by_handle(host)
        {
            slot.window.set_screen_editor_saving(false);
            slot.window.set_screen_save_error(true);
            slot.window.set_screen_editor_switch_blocked(false);
        }
    }
    if let Some((request_id, anchor, _source_text)) = failed_screen_translation {
        runtime.screen_translation.borrow_mut().complete(request_id);
        #[cfg(feature = "screen-translation")]
        show_screen_translation_error(
            request_id,
            anchor,
            state_text(&runtime.state, UiText::WorkerUnavailable),
            runtime,
        );
        #[cfg(not(feature = "screen-translation"))]
        show_screen_translation_preview(
            request_id,
            anchor,
            &_source_text,
            state_text(&runtime.state, UiText::WorkerUnavailable),
            &runtime.translation_previews,
            true,
        );
    }
    if kind != WorkerKind::Speech
        && let Some(session_id) = active_session
    {
        let _ = runtime
            .workers
            .speech
            .send(&SpeechWorkerCommand::Cancel { session_id });
    }
    if affects_dictation {
        runtime.indicator_animation.borrow_mut().stop();
        runtime.recording_overlays.retire_all("worker_exit");
        if let Some(session_id) = active_session {
            report_lost_dictation(kind, session_id, microphone_hung, runtime);
        }
    }

    match runtime.workers.recover(kind, instance_id, exit) {
        Ok(WorkerRecovery::Restarted) => {
            let initialization = match kind {
                WorkerKind::Input => Ok(()),
                WorkerKind::Speech => {
                    let active = runtime.workers.active_speech_backend();
                    runtime.state.borrow_mut().speech_backend_active = Some(active);
                    sync_action_settings(&runtime.settings, &runtime.state);
                    initialize_speech_worker(&runtime.workers, &runtime.state.borrow())
                }
                WorkerKind::Translation => {
                    let mut state = runtime.state.borrow_mut();
                    if defer_translation_prepare && state.local_translation_enabled() {
                        state.translation_prepare_deferred = true;
                        state.translation_reload_on_next_use = true;
                    }
                    initialize_translation_worker(
                        &runtime.workers,
                        &state,
                        defer_translation_prepare,
                    )
                }
                #[cfg(feature = "screen-translation")]
                WorkerKind::Ocr => Ok(()),
            };
            if let Some(settings) = runtime.settings.upgrade() {
                settings.set_runtime_status(
                    state_text(&runtime.state, UiText::RecoveringWorker).into(),
                );
            }
            // A restart that worked is progress; one that did not is trouble.
            // Reading that out of the sentence is what the old classifier got
            // wrong in both directions.
            match initialization {
                Ok(()) if !failed_model_wait => set_indicator_status(
                    &runtime.settings,
                    state_text(&runtime.state, UiText::WorkerRestarted),
                ),
                Ok(()) => {}
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "worker kind={kind:?} recovery=initialization_failed error={error}"
                    ));
                    set_status_problem(
                        &runtime.settings,
                        state_text(&runtime.state, UiText::WorkerRestartFailed),
                    );
                }
            }
        }
        Ok(WorkerRecovery::Deferred) => {
            rust_app_core::diagnostics::log_line(&format!(
                "worker kind={kind:?} instance={instance_id} recovery=deferred_session_end"
            ));
        }
        Ok(WorkerRecovery::Stopping) => {
            rust_app_core::diagnostics::log_line(&format!(
                "worker kind={kind:?} instance={instance_id} recovery=suppressed_stopping"
            ));
        }
        Ok(WorkerRecovery::Stale) => {}
        Err(error) => {
            rust_app_core::diagnostics::log_line(&format!(
                "worker kind={kind:?} recovery=failed error={error}"
            ));
            if kind == WorkerKind::Speech {
                runtime.state.borrow_mut().speech_backend_active = None;
                sync_action_settings(&runtime.settings, &runtime.state);
            }
            if let Some(settings) = runtime.settings.upgrade() {
                settings.set_runtime_status(
                    state_text(&runtime.state, UiText::WorkerUnavailable).into(),
                );
            }
            set_status_problem(
                &runtime.settings,
                state_text(&runtime.state, UiText::WorkerUnavailable),
            );
        }
    }
    if lost_download {
        set_status_problem(
            &runtime.settings,
            state_text(&runtime.state, UiText::ModelDownloadInterrupted),
        );
    }
}

/// The reason for the user: what the services said when they were the reason,
/// else the sentence for the worker's code.
fn failure_in_words(
    locale: UiLocale,
    (reason, remedy): (UiText, Option<dictation_notice::Remedy>),
    attempts: &[TranslationAttemptReport],
) -> (String, Option<dictation_notice::Remedy>) {
    (
        service_limits::dictation_reason(locale, attempts)
            .unwrap_or_else(|| localization::text(locale, reason).to_owned()),
        remedy,
    )
}

/// The dictation that brought the news is still being inserted. The warning
/// waits, so that nothing appears on the screen in the middle of that.
const ALLOWANCE_WARNING_DELAY: std::time::Duration = std::time::Duration::from_millis(1_500);
/// How often the warning looks again whether the screen is free for it.
const ALLOWANCE_WARNING_TRIES: u32 = 10;

/// Warns when a speech service will soon refuse dictations.
fn warn_about_allowance(runtime: &RuntimeUi) {
    let running_out = {
        let mut state = runtime.state.borrow_mut();
        let state = &mut *state;
        state
            .allowance_watch
            .observe(&state.transcription_providers)
    };
    if let Some(running_out) = running_out {
        AllowanceWarning {
            running_out,
            state: Rc::clone(&runtime.state),
            notice: Rc::clone(&runtime.dictation_notice),
            insertion_notice: Rc::clone(&runtime.insertion_notice),
            microphone_notice: Rc::clone(&runtime.microphone_notice),
            rewrite: Rc::clone(&runtime.rewrite),
        }
        .show_later(ALLOWANCE_WARNING_TRIES);
    }
}

/// A warning that waits until it hides nothing: every notice stands beside the
/// pointer.
struct AllowanceWarning {
    running_out: service_limits::RunningOut,
    state: Rc<RefCell<AppState>>,
    notice: Rc<dictation_notice::DictationNoticeController>,
    insertion_notice: Rc<insertion_notice::InsertionNoticeController>,
    microphone_notice: Rc<microphone_notice::MicrophoneNoticeController>,
    rewrite: Rc<rewrite::RewriteController>,
}

impl AllowanceWarning {
    fn show_later(self, tries: u32) {
        Timer::single_shot(ALLOWANCE_WARNING_DELAY, move || {
            if self.show() {
                return;
            }
            if tries > 1 {
                self.show_later(tries - 1);
            } else {
                // The answer to the next dictation brings it again.
                self.state
                    .borrow_mut()
                    .allowance_watch
                    .not_shown(&self.running_out.provider_id);
            }
        });
    }

    fn show(&self) -> bool {
        let state = self.state.borrow();
        if state.indicator_session.is_some()
            || self.insertion_notice.is_shown()
            || self.microphone_notice.is_shown()
            || self.rewrite.is_shown()
        {
            return false;
        }
        let locale = active_locale(state.ui_locale);
        let next = state
            .speech_service_beside(&self.running_out.provider_id)
            .map(|id| {
                providers_view::row_display_name_localized(providers_view::Kind::Speech, id, locale)
            });
        let (heading, reason) = self.running_out.message(locale, next.as_deref());
        self.notice.warn(
            &heading,
            &reason,
            dictation_notice::Remedy::Providers,
            locale,
        )
    }
}

/// Says that a dictation ended with the process that worked on it.
fn report_lost_dictation(
    kind: WorkerKind,
    session_id: SessionId,
    microphone_hung: bool,
    runtime: &RuntimeUi,
) {
    let locale = active_locale(runtime.state.borrow().ui_locale);
    let transcript = runtime.state.borrow().transcripts.get(&session_id).cloned();
    let reason = match (kind, transcript) {
        // The text exists, but nobody knows whether it arrived.
        (WorkerKind::Input, Some(transcript)) => {
            runtime
                .insertion_notice
                .show(transcript, UiText::InsertFailedUnconfirmed, locale);
            return;
        }
        (WorkerKind::Input, None) => UiText::DictationInputLost,
        // The text has been written down, and the input host still inserts it.
        (_, Some(_)) => return,
        (_, None) if microphone_hung => UiText::DictationNoMicrophone,
        (_, None) => UiText::DictationModelFailed,
    };
    runtime.dictation_notice.show(
        UiText::DictationFailed,
        localization::text(locale, reason),
        None,
        locale,
    );
}

fn close_screen_translation_request(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    request_id: RequestId,
    mut on_cancel: impl FnMut(ScreenTranslationCancellation),
) {
    let cancellation = coordinator.borrow_mut().close(request_id);
    if let Some(cancellation) = cancellation {
        on_cancel(cancellation);
    }
}

fn apply_screen_translation_cancellation(
    cancellation: ScreenTranslationCancellation,
    runtime: &RuntimeUi,
) {
    match cancellation {
        ScreenTranslationCancellation::Ocr(request_id) => {
            #[cfg(feature = "screen-translation")]
            {
                runtime
                    .screen_translation
                    .borrow_mut()
                    .discard_pending(request_id);
                let _ = runtime.workers.cancel_ocr(request_id);
            }
            #[cfg(not(feature = "screen-translation"))]
            let _ = request_id;
        }
        ScreenTranslationCancellation::Translation(request_id) => {
            #[cfg(feature = "screen-translation")]
            {
                let cancelled_retry = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(request_id)
                    .is_some_and(|slot| slot.window.get_screen_translating());
                if cancelled_retry {
                    runtime
                        .screen_result_windows
                        .borrow_mut()
                        .retire(request_id, "translation_cancelled");
                }
            }
            let _ = runtime
                .workers
                .translation
                .send(&TranslationWorkerCommand::Cancel { request_id });
            let mut state = runtime.state.borrow_mut();
            state.pending_translations.remove(&request_id);
            #[cfg(feature = "screen-translation")]
            if state
                .queued_screen_translation
                .as_ref()
                .is_some_and(|wait| wait.request.request_id == request_id)
            {
                state.queued_screen_translation = None;
            }
        }
    }
}

#[cfg(feature = "screen-translation")]
fn screen_outcome_for_capture_error(
    error: &rust_platform_windows::screen_capture::CaptureError,
) -> ScreenTranslationOutcome {
    match error {
        rust_platform_windows::screen_capture::CaptureError::ProtectedContent
        | rust_platform_windows::screen_capture::CaptureError::SecureDesktop => {
            ScreenTranslationOutcome::ProtectedContent
        }
        rust_platform_windows::screen_capture::CaptureError::EmptyRegion => {
            ScreenTranslationOutcome::EmptySelection
        }
        _ => ScreenTranslationOutcome::CaptureUnavailable,
    }
}

fn handle_screen_selection_terminal(terminal: SelectionTerminal, runtime: &RuntimeUi) {
    match terminal {
        SelectionTerminal::Selected {
            request_id,
            rect,
            capture,
        } => {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=selected x={} y={} width={} height={}",
                rect.x, rect.y, rect.width, rect.height
            ));
            #[cfg(feature = "screen-translation")]
            {
                let context = runtime
                    .screen_translation
                    .borrow_mut()
                    .take_inventory(request_id)
                    .as_ref()
                    .map(|inventory| ContextCollector::from_inventory(inventory, rect))
                    .unwrap_or_else(ContextCollector::without_window);
                runtime
                    .screen_translation
                    .borrow_mut()
                    .store_context(request_id, context);
                dispatch_screen_capture_to_ocr(request_id, rect, capture, runtime);
            }
            #[cfg(not(feature = "screen-translation"))]
            {
                let _ = capture;
                runtime.screen_translation.borrow_mut().complete(request_id);
            }
        }
        SelectionTerminal::Cancelled { request_id } => {
            #[cfg(feature = "screen-translation")]
            runtime
                .screen_translation
                .borrow_mut()
                .discard_pending(request_id);
            if let Some(cancellation) = runtime.screen_translation.borrow_mut().close(request_id) {
                apply_screen_translation_cancellation(cancellation, runtime);
            }
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=cancelled"
            ));
        }
        SelectionTerminal::Failed { request_id, error } => {
            #[cfg(feature = "screen-translation")]
            runtime
                .screen_translation
                .borrow_mut()
                .discard_pending(request_id);
            runtime.screen_translation.borrow_mut().complete(request_id);
            #[cfg(feature = "screen-translation")]
            {
                let outcome = match &error {
                    SelectionFailure::Capture(error) => screen_outcome_for_capture_error(error),
                    SelectionFailure::EmptySelection => ScreenTranslationOutcome::EmptySelection,
                    SelectionFailure::Runtime(_) => ScreenTranslationOutcome::CaptureUnavailable,
                };
                show_screen_translation_outcome(request_id, None, outcome, runtime);
            }
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=failed error={error}"
            ));
        }
    }
}

#[cfg(feature = "screen-translation")]
fn dispatch_screen_capture_to_ocr(
    request_id: RequestId,
    rect: PhysicalRect,
    capture: rust_platform_windows::screen_capture::DesktopCapture,
    runtime: &RuntimeUi,
) {
    if !runtime
        .screen_translation
        .borrow_mut()
        .selected(request_id, rect)
    {
        rust_app_core::diagnostics::log_line(&format!(
            "screen_translation request={request_id} stage=selected result=stale_ignored"
        ));
        return;
    }
    runtime
        .translation_previews
        .borrow_mut()
        .reserve_current(request_id);
    show_screen_translation_preview(
        request_id,
        rect,
        "",
        state_text(&runtime.state, UiText::ReadingSelectedText),
        &runtime.translation_previews,
        false,
    );
    let language_policy = {
        let state = runtime.state.borrow();
        OcrLanguagePolicy::Prefer(vec![
            state.translation_primary_language.code().to_owned(),
            state.translation_secondary_language.code().to_owned(),
        ])
    };
    let spawn = std::thread::Builder::new()
        .name(format!("screen-ocr-prepare-{request_id}"))
        .spawn(move || {
            let prepare_started = Instant::now();
            let pixel_bytes = u64::from(rect.width)
                .saturating_mul(u64::from(rect.height))
                .saturating_mul(4);
            let limit = rust_ocr_engine::MAX_OCR_IMAGE_BYTES;
            let crop = if pixel_bytes > limit as u64 {
                Err(ScreenTranslationOutcome::OcrSelectionTooLarge)
            } else {
                capture
                    .crop(rect)
                    .map_err(|error| screen_outcome_for_capture_error(&error))
            };
            let result = crop.map(|frame| PreparedScreenOcr {
                language_policy,
                crop: Arc::new(frame),
            });
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=ocr_prepare duration_ms={} result={}",
                prepare_started.elapsed().as_millis(),
                if result.is_ok() { "ready" } else { "failed" }
            ));
            dispatch_runtime_event(RuntimeEvent::ScreenOcrPrepared {
                request_id,
                rect,
                result,
            });
        });
    if let Err(error) = spawn {
        runtime.screen_translation.borrow_mut().complete(request_id);
        show_screen_translation_outcome(
            request_id,
            Some(rect),
            ScreenTranslationOutcome::WorkerFailed,
            runtime,
        );
        rust_app_core::diagnostics::log_line(&format!(
            "screen_translation request={request_id} stage=ocr_prepare result=thread_failed error={error}"
        ));
    }
}

#[cfg(feature = "screen-translation")]
fn handle_prepared_screen_ocr(
    request_id: RequestId,
    rect: PhysicalRect,
    result: Result<PreparedScreenOcr, ScreenTranslationOutcome>,
    runtime: &RuntimeUi,
) {
    if !runtime
        .screen_translation
        .borrow()
        .is_recognizing(request_id)
    {
        rust_app_core::diagnostics::log_line(&format!(
            "screen_translation request={request_id} stage=ocr_prepare result=stale_ignored"
        ));
        return;
    }
    let prepared = match result {
        Ok(prepared) => prepared,
        Err(outcome) => {
            runtime.screen_translation.borrow_mut().complete(request_id);
            show_screen_translation_outcome(request_id, Some(rect), outcome, runtime);
            return;
        }
    };
    if runtime
        .workers
        .send_ocr_capture(
            request_id,
            prepared.language_policy,
            Arc::clone(&prepared.crop),
        )
        .is_err()
    {
        runtime
            .screen_translation
            .borrow_mut()
            .discard_pending(request_id);
        runtime.screen_translation.borrow_mut().complete(request_id);
        show_screen_translation_outcome(
            request_id,
            Some(rect),
            ScreenTranslationOutcome::WorkerFailed,
            runtime,
        );
        return;
    }
    runtime
        .screen_translation
        .borrow_mut()
        .store_crop(request_id, prepared.crop);
    let Some(instance_id) = runtime.workers.current_ocr_instance_id() else {
        runtime
            .screen_translation
            .borrow_mut()
            .discard_pending(request_id);
        runtime.screen_translation.borrow_mut().complete(request_id);
        show_screen_translation_outcome(
            request_id,
            Some(rect),
            ScreenTranslationOutcome::WorkerFailed,
            runtime,
        );
        return;
    };
    Timer::single_shot(ocr_deadline(rect), move || {
        dispatch_runtime_event(RuntimeEvent::OcrWatchdog {
            request_id,
            instance_id,
        });
    });
    rust_app_core::diagnostics::log_line(&format!(
        "screen_translation request={request_id} stage=ocr_dispatched width={} height={}",
        rect.width, rect.height
    ));
    // `JsonWriter::send` serializes synchronously. The owned frame, crop, and
    // command drop here; only the transient pipe payload may remain until the
    // writer flushes it. Pixels never reach history, clipboard, diagnostics,
    // or a temporary file.
}

#[cfg(feature = "screen-translation")]
fn handle_ocr_event(instance_id: u64, event: OcrWorkerEvent, runtime: &RuntimeUi) {
    match event {
        OcrWorkerEvent::Ready {
            protocol_version,
            engine,
        } => {
            let matched = protocol_version == PROTOCOL_VERSION;
            rust_app_core::diagnostics::log_line(&format!(
                "ocr_worker lifecycle=ready protocol_matched={matched} engine={engine}"
            ));
            if !matched {
                set_status_problem(
                    &runtime.settings,
                    state_text(&runtime.state, UiText::WorkerUnavailable),
                );
            }
        }
        OcrWorkerEvent::Recognized {
            request_id,
            lines,
            processing_duration_ms,
            ..
        } => {
            runtime
                .workers
                .complete_ocr_request(request_id, instance_id);
            let Some(anchor) = runtime
                .screen_translation
                .borrow_mut()
                .recognized(request_id)
            else {
                runtime
                    .screen_translation
                    .borrow_mut()
                    .discard_pending(request_id);
                rust_app_core::diagnostics::log_line(&format!(
                    "ocr_worker request={request_id} outcome=recognized result=stale_ignored"
                ));
                return;
            };
            rust_app_core::diagnostics::log_line(&format!(
                "ocr_worker request={request_id} outcome=recognized lines={} duration_ms={processing_duration_ms}",
                lines.len()
            ));
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some(probe) = runtime.screen_replay.as_ref() {
                let mut probe = probe.borrow_mut();
                if probe.request_id == Some(request_id) {
                    probe.record(format!(
                        "request={request_id} real_ocr_lines={}",
                        lines.len()
                    ));
                }
            }
            match reconstruct_text(&lines, MIN_ADMITTED_OCR_CONFIDENCE_MILLI) {
                Ok(reconstructed) => {
                    let Some(crop) = runtime
                        .screen_translation
                        .borrow_mut()
                        .take_crop(request_id)
                    else {
                        runtime
                            .screen_translation
                            .borrow_mut()
                            .discard_pending(request_id);
                        runtime.screen_translation.borrow_mut().complete(request_id);
                        show_screen_translation_outcome(
                            request_id,
                            Some(anchor),
                            ScreenTranslationOutcome::WorkerFailed,
                            runtime,
                        );
                        return;
                    };
                    let expected_text = reconstructed.text;
                    let screen_translation::PreparedScreenBlocks { blocks, left_out } =
                        screen_translation::prepare_screen_blocks(screen_blocks_from_ocr(
                            reconstructed.elements,
                        ));
                    if left_out > 0 {
                        runtime.dense_captures.borrow_mut().insert(request_id);
                        rust_app_core::diagnostics::log_line(&format!(
                            "screen_translation request={request_id} stage=document left_out={left_out}"
                        ));
                    }
                    let created_unix_ms = unix_ms();
                    let context = runtime
                        .screen_translation
                        .borrow_mut()
                        .take_context(request_id);
                    let context = ContextCollector::attach_nearby_text(context, &expected_text);
                    let retained_crop = Arc::clone(&crop);
                    let retention_ms = u64::from(runtime.state.borrow().screenshot_retention_hours)
                        .saturating_mul(60 * 60 * 1_000);
                    let document = match ScreenTranslationDocument::new(
                        request_id,
                        crop,
                        blocks,
                        context,
                        created_unix_ms,
                        created_unix_ms.saturating_add(retention_ms),
                    ) {
                        Ok(document) => document,
                        Err(error) => {
                            runtime.screen_translation.borrow_mut().complete(request_id);
                            show_screen_translation_outcome(
                                request_id,
                                Some(anchor),
                                ScreenTranslationOutcome::WorkerFailed,
                                runtime,
                            );
                            rust_app_core::diagnostics::log_line(&format!(
                                "screen_translation request={request_id} stage=document result=failed error={error:?}"
                            ));
                            return;
                        }
                    };
                    debug_assert_eq!(
                        document.context.nearby_text.as_deref(),
                        Some(expected_text.as_str())
                    );
                    let crop_rect = document.crop_rect();
                    let block_count = document.source_blocks().len();
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_translation request={request_id} stage=document blocks={block_count} crop_width={} crop_height={} context_partial={} created_unix_ms={}",
                        crop_rect.width,
                        crop_rect.height,
                        document.context.partial,
                        document.created_unix_ms,
                    ));
                    let (source_language, target_language) = {
                        #[cfg(all(feature = "inspect", feature = "screen-translation"))]
                        {
                            let intentional_failure =
                                runtime.screen_replay.as_ref().is_some_and(|probe| {
                                    let probe = probe.borrow();
                                    probe.request_id == Some(request_id)
                                        && probe.step() == Some(ReplayStep::WorkerFailure)
                                });
                            if intentional_failure {
                                (
                                    Some(TranslationLanguage::English),
                                    Some(TranslationLanguage::English),
                                )
                            } else {
                                (
                                    None,
                                    runtime.state.borrow().screen_translation_target_language,
                                )
                            }
                        }
                        #[cfg(not(all(feature = "inspect", feature = "screen-translation")))]
                        {
                            (
                                None,
                                runtime.state.borrow().screen_translation_target_language,
                            )
                        }
                    };
                    if let Some(store) = runtime.screenshot_store.as_ref() {
                        runtime.screen_snapshot_io.persist_initial(
                            Arc::clone(store),
                            &document,
                            retained_crop,
                            target_language,
                        );
                    }
                    runtime
                        .screen_translation
                        .borrow_mut()
                        .insert_document(document);
                    begin_screen_translation(
                        ScreenTranslationRequest {
                            request_id,
                            anchor,
                            request_started_unix_ms: created_unix_ms,
                            source_language,
                            target_language,
                        },
                        runtime,
                    );
                }
                Err(_) => {
                    runtime
                        .screen_translation
                        .borrow_mut()
                        .discard_pending(request_id);
                    runtime.screen_translation.borrow_mut().complete(request_id);
                    show_screen_translation_outcome(
                        request_id,
                        Some(anchor),
                        ScreenTranslationOutcome::NoText,
                        runtime,
                    );
                }
            }
        }
        OcrWorkerEvent::Failed {
            request_id, kind, ..
        } => {
            runtime
                .workers
                .complete_ocr_request(request_id, instance_id);
            runtime
                .screen_translation
                .borrow_mut()
                .discard_pending(request_id);
            let Some(anchor) = runtime.screen_translation.borrow_mut().complete(request_id) else {
                return;
            };
            let outcome = match kind {
                OcrFailureKind::ModelUnavailable => ScreenTranslationOutcome::ModelUnavailable,
                OcrFailureKind::LanguageUnavailable => {
                    ScreenTranslationOutcome::LanguageUnavailable
                }
                OcrFailureKind::NoText => ScreenTranslationOutcome::NoText,
                OcrFailureKind::InvalidImage => ScreenTranslationOutcome::CaptureUnavailable,
                OcrFailureKind::Engine => ScreenTranslationOutcome::WorkerFailed,
                OcrFailureKind::Cancelled => ScreenTranslationOutcome::Cancelled,
            };
            show_screen_translation_outcome(request_id, Some(anchor), outcome, runtime);
            rust_app_core::diagnostics::log_line(&format!(
                "ocr_worker request={request_id} outcome=failed kind={kind:?}"
            ));
        }
        OcrWorkerEvent::Cancelled { request_id } => {
            runtime
                .workers
                .complete_ocr_request(request_id, instance_id);
            runtime
                .screen_translation
                .borrow_mut()
                .discard_pending(request_id);
            if let Some(anchor) = runtime.screen_translation.borrow_mut().complete(request_id) {
                show_screen_translation_outcome(
                    request_id,
                    Some(anchor),
                    ScreenTranslationOutcome::Cancelled,
                    runtime,
                );
            }
            rust_app_core::diagnostics::log_line(&format!(
                "ocr_worker request={request_id} outcome=cancelled"
            ));
        }
    }
}

#[cfg(feature = "screen-translation")]
fn take_capture_hold(
    hold: &Mutex<Option<overlay_presenter::PhysicalCapture>>,
) -> Option<overlay_presenter::PhysicalCapture> {
    hold.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// How long the OCR process may take for a capture. A dense one on a slow
/// processor needs far more than the second that a usual capture takes here.
#[cfg(feature = "screen-translation")]
fn ocr_deadline(capture: PhysicalRect) -> std::time::Duration {
    let pixels = u64::from(capture.width) * u64::from(capture.height);
    std::time::Duration::from_secs((30 + pixels / 100_000).min(180))
}

#[cfg(feature = "screen-translation")]
fn show_screen_translation_outcome(
    request_id: RequestId,
    anchor: Option<PhysicalRect>,
    outcome: ScreenTranslationOutcome,
    runtime: &RuntimeUi,
) {
    let message = screen_translation_outcome_text(runtime.state.borrow().ui_locale, outcome);
    if runtime
        .translation_previews
        .borrow()
        .slot_for_request(request_id)
        .is_none()
    {
        runtime
            .translation_previews
            .borrow_mut()
            .reserve_current(request_id);
    }
    show_translation_preview_at(
        request_id,
        anchor.map(TranslationPreviewAnchor::ScreenRegion),
        "",
        message,
        None,
        &runtime.translation_previews,
        true,
    );
    set_status_problem(&runtime.settings, message);
}

#[cfg(feature = "screen-translation")]
fn begin_screen_translation(request: ScreenTranslationRequest, runtime: &RuntimeUi) -> bool {
    let state = &runtime.state;
    let workers = &runtime.workers;
    let screen_translation = &runtime.screen_translation;
    let translation_previews = &runtime.translation_previews;
    let ScreenTranslationRequest {
        request_id,
        anchor,
        request_started_unix_ms,
        source_language,
        target_language,
    } = request;
    let input = screen_translation.borrow().translation_input(request_id);
    let Some((base_revision, blocks, context)) = input else {
        screen_translation.borrow_mut().complete(request_id);
        let message = state_message(
            state,
            UiText::CouldNotStartTranslation,
            &[("error", "screen result unavailable")],
        );
        show_screen_translation_error(request_id, anchor, &message, runtime);
        return false;
    };
    screen_translation
        .borrow_mut()
        .set_requested_target(request_id, target_language);
    let text = blocks
        .iter()
        .map(|block| block.source_text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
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
    if !(path_ready || selected_tier.is_some() && waits_for_local) {
        screen_translation.borrow_mut().complete(request_id);
        show_screen_translation_error(
            request_id,
            anchor,
            state_text(state, UiText::ChooseTranslationRoute),
            runtime,
        );
        return false;
    }
    if !path_ready {
        let wait_budget = state.borrow().translation_model_wait_budget();
        state.borrow_mut().queued_screen_translation = Some(WaitingForModel::new(
            ScreenTranslationRequest {
                request_id,
                anchor,
                request_started_unix_ms,
                source_language,
                target_language,
            },
            wait_budget,
        ));
        if reload_on_next_use
            && let Some(catalog_id) = selected_catalog_id
            && let Err(error) = select_translation_model(workers, state, catalog_id, keep_warm)
        {
            state.borrow_mut().queued_screen_translation = None;
            screen_translation.borrow_mut().complete(request_id);
            let message = state_message(
                state,
                UiText::CouldNotStartTranslation,
                &[("error", &error.to_string())],
            );
            show_screen_translation_error(request_id, anchor, &message, runtime);
            return false;
        }
        show_screen_translation_preview(
            request_id,
            anchor,
            &text,
            state_text(state, UiText::LocalTranslationLoading),
            translation_previews,
            false,
        );
        return false;
    }

    let policy = {
        let state = state.borrow();
        TranslationLanguagePolicy {
            primary: state.translation_primary_language,
            secondary: state.translation_secondary_language,
        }
    };
    show_screen_translation_preview(request_id, anchor, &text, "", translation_previews, false);
    let command = TranslationWorkerCommand::TranslateBlocks {
        request_id,
        base_revision,
        blocks,
        context,
        source_language,
        target_language,
        language_policy: policy,
    };
    // A retry can outlive its capture while waiting for the local model.
    let expired_capture = screen_translation
        .borrow()
        .expired_reused_capture(request_id, unix_ms());
    if let Some(capture_id) = expired_capture {
        invalidate_screen_result_pixels(capture_id, runtime);
        return false;
    }
    if let Err(error) = workers.translation.send(&command) {
        screen_translation.borrow_mut().complete(request_id);
        let message = state_message(
            state,
            UiText::CouldNotStartTranslation,
            &[("error", &error.to_string())],
        );
        show_screen_translation_error(request_id, anchor, &message, runtime);
        false
    } else {
        screen_translation
            .borrow_mut()
            .note_translation_progress(request_id);
        set_indicator_status(&runtime.settings, state_text(state, UiText::TranslatingNow));
        #[cfg(feature = "inspect")]
        observe_screen_replay_dispatch(request_id, &command, runtime);
        true
    }
}

#[cfg(all(feature = "inspect", feature = "screen-translation"))]
fn observe_screen_replay_dispatch(
    request_id: RequestId,
    command: &TranslationWorkerCommand,
    runtime: &RuntimeUi,
) {
    let Some(probe) = runtime.screen_replay.as_ref() else {
        return;
    };
    let handle = {
        let mut probe = probe.borrow_mut();
        #[cfg(windows)]
        if probe.archive_source_edit.is_some() {
            screen_replay::archive_source_edit::observe_dispatch(&mut probe, request_id, command);
            return;
        }
        #[cfg(windows)]
        if probe.observe_manual_retry_dispatch(request_id, command) {
            return;
        }
        if let Some(resume) = probe.partial_resume.as_mut()
            && let TranslationWorkerCommand::TranslateBlocks { blocks, .. } = command
        {
            match resume.dispatched(request_id, blocks) {
                Ok(message) => {
                    probe.request_id = Some(request_id);
                    probe.record(message);
                }
                Err(error) => probe.finish(Err(error)),
            }
            return;
        }
        if probe.request_id != Some(request_id) || !matches!(probe.phase, ReplayPhase::Awaiting(_))
        {
            return;
        }
        probe.translation_dispatched = true;
        probe.record(format!(
            "request={request_id} translate_blocks_send_accepted=true"
        ));
        if probe.step() != Some(ReplayStep::CancelAfterDispatch) {
            return;
        }

        // A first partial can replace this compact window before the next poll.
        let handle = runtime
            .translation_previews
            .borrow()
            .slot_for_request(request_id)
            .and_then(|slot| slint_window_handle(slot.preview.window()));
        let Some(handle) = handle else {
            probe.finish(Err(format!(
                "cancel request={request_id} has no compact preview after dispatch"
            )));
            return;
        };
        let step_number = probe.index + 1;
        probe.record(format!(
            "step={step_number} request={request_id} dispatched_cancel hwnd={handle}"
        ));
        probe.phase = ReplayPhase::CancelClosing(Instant::now());
        probe.begin_cancel(request_id);
        handle
    };
    handle_runtime_event(RuntimeEvent::DismissTranslationPreview(handle), runtime);
}

fn handle_input_event(event: InputHostEvent, runtime: &RuntimeUi) {
    let settings = &runtime.settings;
    let recording_overlays = &runtime.recording_overlays;
    let chooser = &runtime.chooser;
    let chooser_presenter = &runtime.chooser_presenter;
    let action_palette = &runtime.action_palette;
    let action_palette_presenter = &runtime.action_palette_presenter;
    let translation_previews = &runtime.translation_previews;
    let state = &runtime.state;
    let workers = &runtime.workers;
    let indicator_animation = &runtime.indicator_animation;

    match event {
        InputHostEvent::Ready { protocol_version } => {
            if protocol_version == PROTOCOL_VERSION {
                state.borrow_mut().input_ready = true;
                // A restarted process knows nothing of the pause. It hears of
                // it before it gets the shortcuts.
                let paused = state.borrow().input_paused;
                let _ = workers.input.send(&InputHostCommand::SetPaused { paused });
                let operation_id = RequestId::new();
                let bindings = effective_hotkey_bindings(state.borrow().hotkeys.clone());
                state.borrow_mut().pending_hotkeys = Some((operation_id, bindings.clone()));
                if let Err(error) = workers.input.send(&InputHostCommand::SetHotkeys {
                    operation_id,
                    configuration: HotkeyConfiguration { bindings },
                }) {
                    state.borrow_mut().pending_hotkeys = None;
                    let error = error.to_string();
                    set_status_problem(
                        settings,
                        &state_message(state, UiText::CouldNotApplyShortcuts, &[("error", &error)]),
                    );
                    return;
                }
                let avoid_clipboard = state.borrow().avoid_clipboard_insertion;
                let _ = workers
                    .input
                    .send(&InputHostCommand::SetInsertionPolicy { avoid_clipboard });
                let tap_to_record = state.borrow().tap_to_record;
                let _ = workers
                    .input
                    .send(&InputHostCommand::SetRecordingMode { tap_to_record });
                set_runtime_status(settings, state_text(state, UiText::InputReady));
            } else {
                state.borrow_mut().input_ready = false;
                set_runtime_status(settings, state_text(state, UiText::WorkerMismatch));
                set_indicator_status(settings, state_text(state, UiText::InputProtocolMismatch));
            }
        }
        #[cfg(feature = "screen-translation")]
        InputHostEvent::ScreenCaptureRequested { request_id } => {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=requested"
            ));
            let old_screen_request = {
                let old = runtime.translation_previews.borrow().current_request;
                old.filter(|old| {
                    let coordinator = runtime.screen_translation.borrow();
                    coordinator.anchor(*old).is_some() || coordinator.source_text(*old).is_some()
                })
            };
            let begin = runtime.screen_translation.borrow_mut().begin(request_id);
            let ScreenTranslationBegin::Started(cancellation) = begin else {
                let ScreenTranslationBegin::AlreadySelecting { active_request_id } = begin else {
                    unreachable!()
                };
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=requested result=already_selecting_ignored active_request={active_request_id}"
                ));
                return;
            };
            if let Some(store) = runtime.screenshot_store.as_ref() {
                store.register_capture(request_id);
            }
            let keep_draft = runtime
                .active_screen_editor
                .borrow()
                .as_ref()
                .and_then(|active| {
                    let host = runtime
                        .screen_result_windows
                        .borrow()
                        .slot_by_handle(active.host_window_handle)?;
                    (!active.state.can_switch_block(
                        host.window.get_screen_editor_original().as_str(),
                        host.window.get_screen_editor_translation().as_str(),
                    ))
                    .then_some(host.request_id())
                });
            let retired = runtime
                .screen_result_windows
                .borrow_mut()
                .retire_unpinned_except(keep_draft, "superseded");
            if runtime
                .active_screen_editor
                .borrow()
                .as_ref()
                .is_some_and(|active| retired.contains(&active.state.key().request_id))
            {
                close_screen_translation_editor(runtime);
            }
            for retired_request in retired {
                runtime
                    .screen_translation
                    .borrow_mut()
                    .close(retired_request);
            }
            if let Some(slot) = take_superseded_screen_compact(
                &runtime.translation_previews,
                &runtime.screen_translation,
                old_screen_request,
                request_id,
            ) {
                retire_runtime_translation_preview(&slot, "new_screen_translation", runtime);
            }
            if let Some(cancellation) = cancellation {
                apply_screen_translation_cancellation(cancellation, runtime);
            }
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some((rect, capture, timeout)) =
                runtime.screen_replay.as_ref().and_then(|probe| {
                    let probe = probe.borrow();
                    (probe.request_id == Some(request_id)).then(|| {
                        (
                            probe.rect,
                            probe.capture.clone(),
                            probe.step() == Some(ReplayStep::SelectionTimeout),
                        )
                    })
                })
            {
                let terminal = if timeout {
                    SelectionTerminal::Failed {
                        request_id,
                        error: SelectionFailure::Runtime("inspect replay selection timeout".into()),
                    }
                } else {
                    SelectionTerminal::Selected {
                        request_id,
                        rect,
                        capture,
                    }
                };
                handle_screen_selection_terminal(terminal, runtime);
                return;
            }
            let physical_capture = overlay_presenter::PhysicalCapture::begin();
            let excluded = (|| -> Result<(), String> {
                for presenter in [
                    &runtime.recording_overlays.panel.presenter,
                    &runtime.recording_overlays.transparent.presenter,
                    &runtime.chooser_presenter,
                    &runtime.action_palette_presenter,
                ] {
                    let _ = presenter.cloak_for_capture()?;
                }
                runtime.insertion_notice.cloak_for_capture()?;
                runtime.microphone_notice.cloak_for_capture()?;
                runtime.dictation_notice.cloak_for_capture()?;
                runtime.rewrite.cloak_for_capture()?;
                let _ = cloak_compact_previews_owned(&runtime.translation_previews)?;
                let _ = runtime
                    .screen_result_windows
                    .borrow()
                    .cloak_presented_for_capture()?;
                Ok(())
            })();
            if let Err(error) = excluded {
                drop(physical_capture);
                runtime.screen_translation.borrow_mut().complete(request_id);
                show_screen_translation_outcome(
                    request_id,
                    None,
                    ScreenTranslationOutcome::CaptureUnavailable,
                    runtime,
                );
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=capture_exclusion result=failed error={error}"
                ));
                return;
            }
            let hold = Arc::new(Mutex::new(Some(physical_capture)));
            let capture_hold = Arc::clone(&hold);
            let capture_backend = Arc::clone(&runtime.screen_capture_backend);
            let spawn = std::thread::Builder::new()
                .name(format!("screen-capture-{request_id}"))
                .spawn(move || {
                    let capture_started = Instant::now();
                    let panicked = rust_platform_windows::screen_capture::CaptureError::BackendFailure(
                        "the capture thread panicked".to_owned(),
                    );
                    let result = screen_translation::result_or_panic(panicked, || {
                        capture_backend.capture().map(|capture| {
                            let context_started = Instant::now();
                            let inventory = rust_platform_windows::WindowInventory::capture(
                                capture.generation(),
                                capture.bounds(),
                                Instant::now() + std::time::Duration::from_millis(120),
                            );
                            match &inventory {
                                Ok(inventory) => rust_app_core::diagnostics::log_line(&format!(
                                    "screen_translation request={request_id} stage=window_snapshot duration_ms={} windows={} generation={} result=ready",
                                    context_started.elapsed().as_millis(),
                                    inventory.len(),
                                    inventory.generation(),
                                )),
                                Err(error) => rust_app_core::diagnostics::log_line(&format!(
                                    "screen_translation request={request_id} stage=window_snapshot duration_ms={} result=unavailable error_kind={}",
                                    context_started.elapsed().as_millis(),
                                    match error {
                                        rust_platform_windows::WindowSnapshotError::DeadlineExceeded => "deadline",
                                        rust_platform_windows::WindowSnapshotError::Enumeration(_) => "enumeration",
                                    },
                                )),
                            }
                            PreparedScreenCapture {
                                capture,
                                inventory: inventory.ok(),
                            }
                        })
                    });
                    match &result {
                        Ok(prepared) => rust_app_core::diagnostics::log_line(&format!(
                            "screen_translation request={request_id} stage=capture duration_ms={} backend={} outputs={}",
                            capture_started.elapsed().as_millis(),
                            match prepared.capture.backend() {
                                rust_platform_windows::screen_capture::CaptureBackendKind::Primary => "dxgi",
                                rust_platform_windows::screen_capture::CaptureBackendKind::Fallback => "gdi",
                                rust_platform_windows::screen_capture::CaptureBackendKind::Unknown => "unknown",
                            },
                            prepared.capture.output_bounds().len()
                        )),
                        Err(error) => rust_app_core::diagnostics::log_line(&format!(
                            "screen_translation request={request_id} stage=capture duration_ms={} result=failed error={error}",
                            capture_started.elapsed().as_millis()
                        )),
                    }
                    dispatch_runtime_event(RuntimeEvent::ScreenCapturePrepared {
                        request_id,
                        physical_capture: take_capture_hold(&capture_hold),
                        result,
                    });
                });
            if let Err(error) = spawn {
                drop(take_capture_hold(&hold));
                runtime.screen_translation.borrow_mut().complete(request_id);
                show_screen_translation_outcome(
                    request_id,
                    None,
                    ScreenTranslationOutcome::CaptureUnavailable,
                    runtime,
                );
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=capture result=thread_failed error={error}"
                ));
                return;
            }
            Timer::single_shot(screen_translation::SCREEN_CAPTURE_TIMEOUT, move || {
                // Whoever takes the hold reports the result.
                if let Some(overdue) = take_capture_hold(&hold) {
                    // The windows of SayFlex may show again, also this notice.
                    drop(overdue);
                    dispatch_runtime_event(RuntimeEvent::ScreenCaptureOverdue(request_id));
                }
            });
        }
        #[cfg(not(feature = "screen-translation"))]
        InputHostEvent::ScreenCaptureRequested { request_id } => {
            rust_app_core::diagnostics::log_line(&format!(
                "screen_translation request={request_id} stage=requested result=feature_unavailable"
            ));
        }
        InputHostEvent::ScreenCaptureCancelled { request_id } => {
            let terminal = runtime.screen_selection.borrow_mut().cancel(request_id);
            if let Some(terminal) = terminal {
                handle_screen_selection_terminal(terminal, runtime);
            } else {
                runtime.screen_translation.borrow_mut().close(request_id);
                rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=stale_cancel_ignored"
                ));
            }
        }
        InputHostEvent::HotkeysApplied {
            operation_id,
            configuration,
            failures,
        } => {
            let applied = {
                let mut state = state.borrow_mut();
                if commit_hotkeys_if_pending(
                    &mut state,
                    operation_id,
                    configuration.bindings,
                    &failures,
                ) {
                    let _ = save_settings(&state);
                    true
                } else {
                    false
                }
            };
            if applied {
                if let Some(settings) = settings.upgrade() {
                    settings.set_hotkey_capture_index(-1);
                    settings.set_hotkey_capture_label("".into());
                    settings.set_hotkey_capture_value("".into());
                    settings.set_hotkey_capture_valid(false);
                }
                sync_action_settings(settings, state);
                if let Some(failure) = failures.first() {
                    sync_hotkey_capture_status(settings, state, Some(failure.reason));
                    rust_app_core::diagnostics::log_line(&format!(
                        "hotkeys action={:?} result=rejected reason={:?} detail={}",
                        failure.action, failure.reason, failure.message
                    ));
                } else {
                    set_indicator_status(settings, state_text(state, UiText::ShortcutsUpdated));
                }
            }
        }
        InputHostEvent::HotkeysRejected {
            operation_id,
            action,
            reason,
            message,
        } => {
            let rejected = {
                let mut state = state.borrow_mut();
                reject_hotkeys_if_pending(&mut state, operation_id, action, reason)
            };
            if rejected {
                if let Some(settings) = settings.upgrade()
                    && settings.get_hotkey_capture_index() >= 0
                {
                    settings.set_hotkey_capture_valid(false);
                }
                sync_action_settings(settings, state);
                sync_hotkey_capture_status(settings, state, Some(reason));
                rust_app_core::diagnostics::log_line(&format!(
                    "hotkeys action={action:?} result=rejected reason={reason:?} detail={message}"
                ));
            }
        }
        InputHostEvent::PauseChanged { paused } => {
            state.borrow_mut().input_paused = paused;
            sync_action_settings(settings, state);
            set_indicator_status(
                settings,
                if paused {
                    state_text(state, UiText::InputPaused)
                } else {
                    state_text(state, UiText::InputResumed)
                },
            );
        }
        InputHostEvent::DictationBegin {
            session_id,
            started_unix_ms,
            target,
        } => {
            state.borrow_mut().open_gesture_session = Some(session_id);
            let refuse = |reason: &str, remedy| {
                runtime.dictation_notice.show(
                    UiText::DictationNotStarted,
                    reason,
                    remedy,
                    active_locale(state.borrow().ui_locale),
                );
            };
            if state.borrow().updates.is_installing() {
                refuse(state_text(state, UiText::UpdateIsInstalling), None);
                return;
            }
            if !state.borrow().input_ready {
                set_status_problem(settings, state_text(state, UiText::InputWorkerNotReady));
                refuse(state_text(state, UiText::InputWorkerNotReady), None);
                return;
            }
            let (path_ready, worker_ready, waits_for_local) = {
                let state = state.borrow();
                (
                    state.speech_path_can_start(),
                    state.speech_worker_ready,
                    state.speech_waits_for_local(),
                )
            };
            if !path_ready {
                let app = state.borrow();
                if let Some(failure) = app
                    .selected_speech_install_failure()
                    .filter(|_| worker_ready)
                {
                    let status = failure.status(active_locale(app.ui_locale));
                    if failure.cancelled {
                        set_indicator_status(settings, &status);
                    } else {
                        set_status_problem(settings, &status);
                    }
                    refuse(&status, Some(dictation_notice::Remedy::Models));
                    return;
                }
                let message = if !worker_ready {
                    UiText::SpeechServiceStarting
                } else if waits_for_local
                    && app.speech_inventory_check == Some(SpeechInventoryCheck::Pending)
                {
                    UiText::CheckingSpeechModelFiles
                } else if waits_for_local {
                    UiText::SpeechModelPreparing
                } else {
                    UiText::NoTranscriptionProviderReady
                };
                set_indicator_status(settings, state_text(state, message));
                refuse(
                    state_text(state, message),
                    (message == UiText::NoTranscriptionProviderReady)
                        .then_some(dictation_notice::Remedy::Providers),
                );
                return;
            }
            if state.borrow().indicator_session.is_some() {
                set_indicator_status(
                    settings,
                    state_text(state, UiText::FinishingPreviousDictation),
                );
                refuse(state_text(state, UiText::FinishingPreviousDictation), None);
                return;
            }
            let begin = state
                .borrow_mut()
                .registry
                .begin(session_id, started_unix_ms);
            match begin {
                Ok(BeginDisposition::Started) => {}
                Ok(BeginDisposition::AlreadyKnown) => return,
                Err(_) => {
                    let _ = workers
                        .speech
                        .send(&SpeechWorkerCommand::Cancel { session_id });
                    return;
                }
            }
            {
                let mut state = state.borrow_mut();
                state.targets.insert(session_id, target);
                state.indicator_session = Some(session_id);
                state.active_visualizer_style = Some(state.visualizer_style);
            }
            if let Err(error) = workers.speech.send(&SpeechWorkerCommand::Begin {
                session_id,
                started_unix_ms,
            }) {
                let mut state = state.borrow_mut();
                let message = render(
                    active_locale(state.ui_locale),
                    UiText::CouldNotStartRecording,
                    &[("error", &error.to_string())],
                );
                let _ = state.registry.fail(session_id);
                state.targets.remove(&session_id);
                state.indicator_session = None;
                state.active_visualizer_style = None;
                drop(state);
                set_status_problem(settings, &message);
                refuse(&message, None);
                return;
            }
            runtime.dictation_notice.hide("dictation_started");
            state.borrow_mut().expect_speech_capture_reply(
                session_id,
                SpeechCaptureReply::Listening,
                Instant::now(),
            );
            let active_style = state.borrow().active_visualizer_style.unwrap_or_default();
            indicator_animation.borrow_mut().set_style(active_style);
            if active_style == VisualizerStyle::Off {
                indicator_animation.borrow_mut().stop();
            } else {
                indicator_animation.borrow_mut().begin_listening();
            }
            recording_overlays.set_style(active_style);
            recording_overlays.retire_inactive_surface(active_style);
            if let Some(overlay) = recording_overlays.for_style(active_style) {
                overlay.indicator.set_processing(false);
                overlay.indicator.set_waiting_opacity(0.0);
                overlay.indicator.set_signal_opacity(0.54);
                overlay.indicator.set_disc_opacity(1.0);
                show_indicator(
                    &overlay.indicator,
                    &overlay.presenter,
                    overlay.transparent,
                    Some(target.window_handle),
                );
            }
            set_indicator_status(settings, state_text(state, UiText::Listening));
        }
        InputHostEvent::DictationEnd { session_id, target } => {
            let disposition = {
                let mut state = state.borrow_mut();
                state
                    .open_gesture_session
                    .take_if(|open| *open == session_id);
                let disposition = state.registry.end(session_id);
                if disposition == Ok(EndDisposition::StartProcessing) {
                    // The initial accessibility probe ran in parallel with recording.
                    // A release can attach its proof to the original target only.
                    if let Some(focus) = target.uia_focus
                        && let Some(original) = state.targets.get_mut(&session_id)
                        && *original
                            == (TargetSnapshot {
                                uia_focus: None,
                                ..target
                            })
                    {
                        original.uia_focus = Some(focus);
                    }
                    state.release_started.insert(session_id, Instant::now());
                }
                disposition
            };
            if disposition == Ok(EndDisposition::StartProcessing)
                && state.borrow().indicator_session == Some(session_id)
            {
                if let Err(error) = workers
                    .speech
                    .send(&SpeechWorkerCommand::End { session_id })
                {
                    let mut state = state.borrow_mut();
                    let message = render(
                        active_locale(state.ui_locale),
                        UiText::CouldNotFinishRecording,
                        &[("error", &error.to_string())],
                    );
                    let _ = state.registry.fail(session_id);
                    state.targets.remove(&session_id);
                    state.indicator_session = None;
                    state.active_visualizer_style = None;
                    indicator_animation.borrow_mut().stop();
                    recording_overlays.retire_all("speech_end_send_failed");
                    set_status_problem(settings, &message);
                    return;
                }
                state.borrow_mut().expect_speech_capture_reply(
                    session_id,
                    SpeechCaptureReply::Processing,
                    Instant::now(),
                );
                if state.borrow().active_visualizer_style != Some(VisualizerStyle::Off) {
                    indicator_animation.borrow_mut().begin_processing();
                }
                if let Some(active_style) = state.borrow().active_visualizer_style
                    && let Some(overlay) = recording_overlays.for_style(active_style)
                {
                    let indicator = &overlay.indicator;
                    indicator.set_processing(true);
                    indicator.set_signal_opacity(0.72);
                    indicator.set_disc_opacity(0.82);
                }
                let words = settings_view::speech_working_words(&state.borrow());
                set_indicator_status(settings, words);
            }
        }
        InputHostEvent::InsertLastRequested { target } => {
            let resolution = state.borrow_mut().request_insert_last(target);
            match resolution {
                InsertLastResolution::Insert(transcript) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "insert_last decision=insert session={} target_pid={}",
                        transcript.session_id, target.process_id
                    ));
                    let _ = workers.input.send(&InputHostCommand::InsertTranscript {
                        transcript,
                        target,
                        add_trailing_space: false,
                    });
                }
                InsertLastResolution::Await(session_id) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "insert_last decision=await session={session_id} target_pid={}",
                        target.process_id
                    ));
                    set_indicator_status(
                        settings,
                        state_text(state, UiText::DictationStillProcessing),
                    );
                }
                InsertLastResolution::LoadHistory => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "insert_last decision=load_history target_pid={}",
                        target.process_id
                    ));
                    let _ = workers.speech.send(&SpeechWorkerCommand::GetHistory {
                        limit: HISTORY_LIMIT,
                    });
                    set_indicator_status(
                        settings,
                        state_text(state, UiText::LoadingLatestTranscript),
                    );
                }
                InsertLastResolution::Unavailable(_message) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "insert_last decision=unavailable target_pid={}",
                        target.process_id
                    ));
                    let reason = state_text(state, UiText::NoTranscriptToInsert);
                    set_indicator_status(settings, reason);
                    runtime.dictation_notice.show(
                        UiText::DictationInsertionFailed,
                        reason,
                        None,
                        active_locale(state.borrow().ui_locale),
                    );
                }
            }
        }
        InputHostEvent::SelectionCaptureStarted {
            request_id,
            intent,
            target: _,
            started_unix_ms,
        } => {
            let mut app = state.borrow_mut();
            app.pending_selection_captures
                .insert(request_id, started_unix_ms);
            app.selection_release_gates
                .insert(request_id, SelectionReleaseGate::Pending);
            drop(app);
            if intent == TextActionIntent::Translate {
                let slot = translation_previews.borrow().current();
                if !slot.preview.get_pinned() {
                    retire_runtime_translation_preview(&slot, "new_translation", runtime);
                    translation_previews.borrow_mut().current_request = None;
                }
            }
            set_indicator_status(settings, state_text(state, UiText::ReadingSelectedText));
        }
        InputHostEvent::SelectionCaptured {
            request_id,
            intent,
            target,
            text,
            timing,
        } => {
            let request_started_unix_ms = {
                let mut app = state.borrow_mut();
                if timing.release_wait_ms.is_some() {
                    app.selection_release_gates
                        .insert(request_id, SelectionReleaseGate::Released);
                }
                app.pending_selection_captures
                    .remove(&request_id)
                    .unwrap_or_else(unix_ms)
            };
            rust_app_core::diagnostics::log_line(&format!(
                "translation_pipeline request={} stage=selection_captured release_wait_ms={:?} \
uia_ms={:?} clipboard_ms={:?} total_ms={}",
                request_id,
                timing.release_wait_ms,
                timing.uia_ms,
                timing.clipboard_ms,
                timing.total_ms,
            ));
            handle_text_action(
                request_id,
                intent,
                target,
                text,
                request_started_unix_ms,
                settings,
                chooser,
                chooser_presenter,
                action_palette,
                action_palette_presenter,
                translation_previews,
                state,
                workers,
            );
        }
        InputHostEvent::SelectionInputReleased {
            request_id,
            release_wait_ms,
        } => {
            let deferred = {
                let mut app = state.borrow_mut();
                let (next, deferred) = release_gate_after_input_release(
                    app.selection_release_gates.remove(&request_id),
                );
                if let Some(next) = next {
                    app.selection_release_gates.insert(request_id, next);
                }
                deferred
            };
            rust_app_core::diagnostics::log_line(&format!(
                "translation_pipeline request={} stage=input_released release_wait_ms={}",
                request_id, release_wait_ms,
            ));
            if let Some((target, text)) = deferred {
                let expected = state
                    .borrow()
                    .replacement
                    .as_ref()
                    .filter(|pending| pending.request_id == request_id)
                    .and_then(|pending| pending.expected.clone());
                let _ = workers.input.send(&InputHostCommand::ReplaceSelection {
                    request_id,
                    target,
                    text,
                    expected,
                });
            }
        }
        InputHostEvent::SelectionInputReleaseFailed {
            request_id,
            message,
        } => {
            let had_deferred_replacement = {
                let mut app = state.borrow_mut();
                let (next, deferred) = release_gate_after_input_release_failure(
                    app.selection_release_gates.remove(&request_id),
                    message.clone(),
                );
                if let Some(next) = next {
                    app.selection_release_gates.insert(request_id, next);
                }
                deferred
            };
            rust_app_core::diagnostics::log_line(&format!(
                "translation_pipeline request={} stage=input_release_failed",
                request_id,
            ));
            if had_deferred_replacement {
                set_indicator_status(
                    settings,
                    &state_message(state, UiText::TranslationReadyBut, &[("message", &message)]),
                );
                offer_unplaced_replacement(request_id, UiText::InsertFailedModifiersBusy, runtime);
            }
        }
        InputHostEvent::SelectionCaptureFailed {
            request_id,
            message,
            ..
        } => {
            let mut app = state.borrow_mut();
            app.pending_selection_captures.remove(&request_id);
            app.selection_release_gates.remove(&request_id);
            drop(app);
            set_indicator_status(
                settings,
                &state_message(state, UiText::SelectionIssue, &[("message", &message)]),
            );
        }
        InputHostEvent::InsertionDispatched { session_id } => {
            // The paste command reached the target. Waiting for the clipboard
            // transaction to settle (up to 2.5 s) kept the visualizer on the
            // screen after the text had already appeared.
            let owns_indicator = {
                let mut state = state.borrow_mut();
                // Anything older belongs to a paste that failed later on.
                state.inserted_after.clear();
                if let Some(started) = state.release_started.get(&session_id).copied() {
                    state
                        .inserted_after
                        .insert(session_id, started.elapsed().as_millis() as u64);
                }
                if state.indicator_session == Some(session_id) {
                    state.indicator_session = None;
                    state.active_visualizer_style = None;
                    true
                } else {
                    false
                }
            };
            if owns_indicator {
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("insertion_dispatched");
            }
        }
        InputHostEvent::InsertionCompleted {
            session_id,
            method,
            delivery,
            dispatch_duration_ms,
        } => {
            runtime.insertion_notice.resolve(session_id);
            let (owns_indicator, total_after_release_ms, transcript_latency) = {
                let mut state = state.borrow_mut();
                state.targets.remove(&session_id);
                let total = state
                    .release_started
                    .remove(&session_id)
                    .map(|started| started.elapsed().as_millis() as u64);
                let total = state.inserted_after.remove(&session_id).or(total);
                let transcript_latency = state
                    .transcripts
                    .get(&session_id)
                    .map(|transcript| transcript.latency);
                let owns_indicator = if state.indicator_session == Some(session_id) {
                    state.indicator_session = None;
                    state.active_visualizer_style = None;
                    true
                } else {
                    false
                };
                (owns_indicator, total, transcript_latency)
            };
            if owns_indicator {
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("insertion_completed");
            }
            let method_name = match method {
                rust_protocol::InsertionMethod::NativeEditMessage => "native_edit_message",
                rust_protocol::InsertionMethod::ClipboardTransaction => "clipboard_transaction",
                rust_protocol::InsertionMethod::WezTermCli => "wezterm_cli",
                rust_protocol::InsertionMethod::UnicodeInput => "unicode_input",
            };
            let delivery_name = match delivery {
                rust_protocol::InsertionDelivery::Committed => "committed",
                rust_protocol::InsertionDelivery::PayloadRead => "payload_read",
                rust_protocol::InsertionDelivery::Verified => "verified",
                rust_protocol::InsertionDelivery::Dispatched => "dispatched",
            };
            if let Some(total) = total_after_release_ms {
                let latency = transcript_latency.unwrap_or_default();
                rust_app_core::diagnostics::log_line(&format!(
                    "latency session={} release_to_insert_ms={} insertion_dispatch_ms={} \
audio_finalize_ms={} preprocessing_ms={} final_queue_wait_ms={} inference_ms={} \
speculative_reuse={} method={} delivery={}",
                    session_id,
                    total,
                    dispatch_duration_ms,
                    latency.audio_finalize_ms,
                    latency.preprocessing_ms,
                    latency.final_queue_wait_ms,
                    latency.inference_ms,
                    latency.speculative_reuse,
                    method_name,
                    delivery_name,
                ));
            }
            let elapsed = total_after_release_ms.unwrap_or(dispatch_duration_ms);
            // User-facing status carries no internal session id.
            let elapsed = elapsed.to_string();
            let status = match delivery {
                rust_protocol::InsertionDelivery::Committed => state_message(
                    state,
                    UiText::InsertedTargetAdapter,
                    &[("milliseconds", &elapsed)],
                ),
                rust_protocol::InsertionDelivery::PayloadRead => state_message(
                    state,
                    UiText::InsertedPrivateTransaction,
                    &[("milliseconds", &elapsed)],
                ),
                rust_protocol::InsertionDelivery::Verified => state_message(
                    state,
                    UiText::VerifiedInsertion,
                    &[("milliseconds", &elapsed)],
                ),
                rust_protocol::InsertionDelivery::Dispatched => state_message(
                    state,
                    UiText::PasteDispatched,
                    &[("milliseconds", &elapsed)],
                ),
            };
            set_indicator_status(settings, &status);
        }
        InputHostEvent::Recovered { session_id: _ } => {
            set_indicator_status(settings, state_text(state, UiText::LatestTranscriptCopied));
        }
        InputHostEvent::SelectionReplaced { request_id } => {
            state
                .borrow_mut()
                .replacement
                .take_if(|pending| pending.request_id == request_id);
            set_indicator_status(settings, state_text(state, UiText::ReplacementSent));
        }
        InputHostEvent::TextCopied { request_id } => {
            if files_view::copied(request_id, true, settings, state) {
                return;
            }
            if settings_view::finish_translator_copy(
                runtime.translator.upgrade().as_ref(),
                state,
                request_id,
                true,
            ) {
                return;
            }
            set_indicator_status(settings, state_text(state, UiText::CopiedToClipboard));
            #[cfg(feature = "screen-translation")]
            finish_screen_copy(
                request_id,
                true,
                &runtime.screen_result_windows,
                &runtime.state,
            );
            #[cfg(not(feature = "screen-translation"))]
            let _ = request_id;
        }
        InputHostEvent::Failed {
            session_id,
            request_id,
            code,
            message,
        } => {
            rust_app_core::diagnostics::log_line(&format!(
                "input_host_action result=failed session={session_id:?} code={code} message={message}"
            ));
            if session_id.is_none()
                && request_id.is_none()
                && let Some((heading, reason)) = dictation_notice::refused_shortcut(&code)
            {
                let reason = state_text(state, reason);
                set_indicator_status(settings, reason);
                runtime.dictation_notice.show(
                    heading,
                    reason,
                    None,
                    active_locale(state.borrow().ui_locale),
                );
                return;
            }
            if session_id.is_none()
                && code == "copy_text"
                && let Some(request_id) = request_id
                && (files_view::copied(request_id, false, settings, state)
                    || settings_view::finish_translator_copy(
                        runtime.translator.upgrade().as_ref(),
                        state,
                        request_id,
                        false,
                    ))
            {
                return;
            }
            #[cfg(feature = "screen-translation")]
            if let Some(request_id) = request_id {
                finish_screen_copy(
                    request_id,
                    false,
                    &runtime.screen_result_windows,
                    &runtime.state,
                );
            }
            if let Some(request_id) = request_id
                && let Some(reason) = insertion_notice::failure_reason(&code)
                && offer_unplaced_replacement(request_id, reason, runtime)
            {
                set_indicator_status(settings, state_text(state, reason));
                return;
            }
            let owns_indicator = {
                let mut state = state.borrow_mut();
                if session_id.is_some() && state.indicator_session == session_id {
                    state.indicator_session = None;
                    state.active_visualizer_style = None;
                    true
                } else {
                    false
                }
            };
            if owns_indicator {
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("insertion_failed");
            }
            // A dictation that could not be inserted is shown to the user with
            // a way to insert or copy it. The status line alone was invisible.
            let notice = insertion_notice::failure_reason(&code).and_then(|reason| {
                let state = state.borrow();
                let transcript = session_id.and_then(|id| state.transcripts.get(&id).cloned())?;
                Some((transcript, reason, active_locale(state.ui_locale)))
            });
            if let Some((transcript, reason, locale)) = notice {
                set_indicator_status(settings, text(locale, reason));
                runtime.dictation_notice.withdraw_warning();
                runtime.insertion_notice.show(transcript, reason, locale);
                return;
            }
            set_indicator_status(
                settings,
                &state_message(
                    state,
                    UiText::TechnicalFailure,
                    &[("code", &code), ("message", &message)],
                ),
            );
        }
    }
}

/// Accepts the input host's answer to the pending shortcut request.
///
/// `registered` is what Windows accepted; `failures` are the actions it
/// refused. The user's choice (`state.hotkeys`) takes the requested set,
/// except where the request *changed* an action and Windows refused the new
/// chord: that edit did not happen, so the previous choice stays. A refused
/// chord the user did not change — another application holding it right now —
/// stays chosen and is reported, so it is retried on the next start instead of
/// being saved as switched off.
fn commit_hotkeys_if_pending(
    state: &mut AppState,
    operation_id: RequestId,
    registered: HotkeyBindings,
    failures: &[HotkeyFailure],
) -> bool {
    let Some((pending, requested)) = state.pending_hotkeys.take() else {
        return false;
    };
    if pending != operation_id {
        state.pending_hotkeys = Some((pending, requested));
        return false;
    }
    let mut chosen = requested.clone();
    for failure in failures {
        let action = failure.action;
        if requested.binding(action) != state.hotkeys.binding(action) {
            *chosen.binding_mut(action) = *state.hotkeys.binding(action);
        }
    }
    state.hotkey_errors = failures
        .iter()
        .map(|failure| (failure.action, failure.reason))
        .collect();
    state.hotkeys = chosen;
    state.registered_hotkeys = registered;
    state.layout_enabled = state.hotkeys.binding(HotkeyAction::CorrectLayout).enabled;
    state.translation_enabled = state.hotkeys.binding(HotkeyAction::Translate).enabled;
    true
}

fn reject_hotkeys_if_pending(
    state: &mut AppState,
    operation_id: RequestId,
    action: Option<HotkeyAction>,
    reason: HotkeyRejection,
) -> bool {
    let matches = state
        .pending_hotkeys
        .as_ref()
        .is_some_and(|(pending, _)| *pending == operation_id);
    if matches {
        state.pending_hotkeys = None;
        state.hotkey_errors.clear();
        if let Some(action) = action {
            state.hotkey_errors.insert(action, reason);
        }
    }
    matches
}

#[allow(clippy::too_many_arguments)]
fn handle_text_action(
    request_id: RequestId,
    intent: TextActionIntent,
    target: TargetSnapshot,
    text: String,
    request_started_unix_ms: u64,
    settings: &slint::Weak<SettingsWindow>,
    chooser: &slint::Weak<SelectionChooser>,
    chooser_presenter: &OverlayPresenter,
    action_palette: &slint::Weak<ActionPalette>,
    action_palette_presenter: &OverlayPresenter,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    match intent {
        TextActionIntent::CorrectLayout => {
            if state.borrow().layout_enabled {
                show_layout_chooser(
                    request_id,
                    target,
                    text,
                    settings,
                    chooser,
                    chooser_presenter,
                    state,
                    workers,
                );
            } else {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&request_id);
                set_indicator_status(
                    settings,
                    state_text(state, UiText::LayoutCorrectionDisabled),
                );
            }
        }
        TextActionIntent::Translate => {
            let (always_ask, layout_enabled, translation_enabled, delivery) = {
                let state = state.borrow();
                (
                    state.text_action_mode == TextActionMode::AlwaysPalette,
                    state.layout_enabled,
                    state.translation_enabled,
                    state.translation_delivery,
                )
            };
            if always_ask && translation_enabled {
                show_action_palette(
                    request_id,
                    target,
                    text,
                    request_started_unix_ms,
                    layout_enabled,
                    translation_enabled,
                    action_palette,
                    action_palette_presenter,
                    state,
                    workers,
                );
                return;
            }
            begin_selection_translation(
                SelectionTranslationRequest {
                    request_id,
                    target,
                    text,
                    delivery,
                    request_started_unix_ms,
                    source_language: None,
                    target_language: None,
                },
                settings,
                translation_previews,
                state,
                workers,
            );
        }
        // `RewriteController` takes these events before they come here.
        TextActionIntent::Rewrite => {}
        TextActionIntent::Adaptive => {
            let (layout_enabled, translation_enabled, mode, delivery) = {
                let state = state.borrow();
                (
                    state.layout_enabled,
                    state.translation_enabled,
                    state.text_action_mode,
                    state.translation_delivery,
                )
            };
            let enabled_count = usize::from(layout_enabled) + usize::from(translation_enabled);
            if enabled_count == 0 {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&request_id);
                set_indicator_status(settings, state_text(state, UiText::AllTextActionsDisabled));
                return;
            }
            if enabled_count == 1 && mode == TextActionMode::Adaptive {
                if translation_enabled {
                    begin_selection_translation(
                        SelectionTranslationRequest {
                            request_id,
                            target,
                            text,
                            delivery,
                            request_started_unix_ms,
                            source_language: None,
                            target_language: None,
                        },
                        settings,
                        translation_previews,
                        state,
                        workers,
                    );
                } else {
                    show_layout_chooser(
                        request_id,
                        target,
                        text,
                        settings,
                        chooser,
                        chooser_presenter,
                        state,
                        workers,
                    );
                }
                return;
            }

            show_action_palette(
                request_id,
                target,
                text,
                request_started_unix_ms,
                layout_enabled,
                translation_enabled,
                action_palette,
                action_palette_presenter,
                state,
                workers,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn show_action_palette(
    request_id: RequestId,
    target: TargetSnapshot,
    text: String,
    request_started_unix_ms: u64,
    layout_enabled: bool,
    translation_enabled: bool,
    action_palette: &slint::Weak<ActionPalette>,
    action_palette_presenter: &OverlayPresenter,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    // A palette that is still open belongs to an earlier press of the shortcut.
    close_action_palette(
        action_palette,
        action_palette_presenter,
        state,
        workers,
        "superseded",
    );
    state.borrow_mut().pending_text_action = Some(PendingTextAction {
        request_id,
        target,
        text: text.clone(),
        request_started_unix_ms,
    });
    if let Some(palette) = action_palette.upgrade() {
        palette.set_prepared(false);
        let ticket = match action_palette_presenter.begin_prepare() {
            Ok(ticket) => ticket,
            Err(error) => {
                rust_app_core::diagnostics::log_line(&format!(
                    "action_palette_overlay transition=failed stage=begin_prepare \
error={error}"
                ));
                state.borrow_mut().pending_text_action = None;
                release_selection(request_id, state, workers);
                return;
            }
        };
        palette.set_source_panel_height(adaptive_text_panel_height(&text, 70, 2, 4, 15.0, 16.0));
        palette.set_source_text(text.into());
        palette.set_hotkey(format_hotkey(state.borrow().hotkeys.translate.spec).into());
        palette.set_translation_enabled(translation_enabled);
        palette.set_layout_enabled(layout_enabled);
        let configured = slint_window_handle(palette.window())
            .ok_or_else(|| "native action-palette HWND is unavailable".to_owned())
            .and_then(|handle| {
                rust_platform_windows::configure_action_window_for_target(
                    handle,
                    target.window_handle,
                )
            });
        if let Err(error) = configured {
            action_palette_presenter.abort_prepare(palette.window(), ticket, "configure", &error);
            state.borrow_mut().pending_text_action = None;
            release_selection(request_id, state, workers);
            return;
        }
        palette.set_prepared(true);
        if let Err(error) = action_palette_presenter.await_frame(palette.window(), ticket) {
            palette.set_prepared(false);
            action_palette_presenter.abort_prepare(palette.window(), ticket, "await_frame", &error);
            state.borrow_mut().pending_text_action = None;
            release_selection(request_id, state, workers);
        }
    }
}

fn begin_selection_translation(
    request: SelectionTranslationRequest,
    settings: &slint::Weak<SettingsWindow>,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    let SelectionTranslationRequest {
        request_id,
        target,
        text,
        delivery,
        request_started_unix_ms,
        source_language,
        target_language,
    } = request;
    let (source_language, target_language) = match (source_language, target_language) {
        (None, None) if state.borrow().selection_english_to_russian => (
            Some(TranslationLanguage::English),
            Some(TranslationLanguage::Russian),
        ),
        direction => direction,
    };
    {
        let mut state = state.borrow_mut();
        if let Some(wait) = state.queued_selection_translation.take() {
            state
                .selection_release_gates
                .remove(&wait.request.request_id);
        }
    }
    let (
        enabled,
        selected_tier,
        selected_catalog_id,
        path_ready,
        waits_for_local,
        reload_on_next_use,
        keep_warm,
    ) = {
        let state = state.borrow();
        (
            state.translation_enabled,
            state.selected_translation_tier,
            state.selected_translation_model_id.clone(),
            state.translation_path_can_start(),
            state.translation_waits_for_local(),
            state.translation_reload_on_next_use,
            state.translation_keep_warm,
        )
    };
    if !enabled {
        state
            .borrow_mut()
            .selection_release_gates
            .remove(&request_id);
        let message = state_text(state, UiText::TranslationDisabled);
        set_status_problem(settings, message);
        show_selection_translation_preview(
            request_id,
            target,
            &text,
            message,
            translation_previews,
            true,
        );
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={request_id} stage=rejected \
reason=translation_disabled"
        ));
        return;
    }
    if !(path_ready || selected_tier.is_some() && waits_for_local) {
        state
            .borrow_mut()
            .selection_release_gates
            .remove(&request_id);
        let message = state_text(state, UiText::ChooseTranslationRoute);
        set_status_problem(settings, message);
        show_selection_translation_preview(
            request_id,
            target,
            &text,
            message,
            translation_previews,
            true,
        );
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={request_id} stage=rejected reason=no_selected_model"
        ));
        return;
    }
    if !path_ready {
        let wait_budget = state.borrow().translation_model_wait_budget();
        state.borrow_mut().queued_selection_translation = Some(WaitingForModel::new(
            SelectionTranslationRequest {
                request_id,
                target,
                text,
                delivery,
                request_started_unix_ms,
                source_language,
                target_language,
            },
            wait_budget,
        ));
        if reload_on_next_use
            && let Some(catalog_id) = selected_catalog_id
            && let Err(error) = select_translation_model(workers, state, catalog_id, keep_warm)
        {
            state.borrow_mut().queued_selection_translation = None;
            state
                .borrow_mut()
                .selection_release_gates
                .remove(&request_id);
            set_status_problem(
                settings,
                &state_message(
                    state,
                    UiText::CouldNotStartTranslation,
                    &[("error", &error.to_string())],
                ),
            );
            return;
        }
        set_indicator_status(settings, state_text(state, UiText::LocalTranslationLoading));
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={request_id} stage=queued reason=model_loading"
        ));
        return;
    }

    if delivery == TranslationDelivery::Preview {
        translation_previews
            .borrow_mut()
            .reserve_current(request_id);
    }

    let language_policy = TranslationLanguagePolicy {
        primary: state.borrow().translation_primary_language,
        secondary: state.borrow().translation_secondary_language,
    };
    state.borrow_mut().pending_translations.insert(
        request_id,
        PendingTranslation {
            origin: TranslationOrigin::Selection { target, delivery },
            source_text: text.clone(),
            source_language,
            target_language,
            language_policy,
            started: Instant::now(),
            request_started_unix_ms,
            first_partial_shown: false,
            stable_paragraphs: None,
        },
    );
    if let Err(error) = workers
        .translation
        .send(&TranslationWorkerCommand::Translate {
            request_id,
            text,
            source_language,
            target_language,
            language_policy,
        })
    {
        {
            let mut app = state.borrow_mut();
            app.pending_translations.remove(&request_id);
            app.selection_release_gates.remove(&request_id);
        }
        translation_previews
            .borrow_mut()
            .clear_current_request(request_id);
        set_status_problem(
            settings,
            &state_message(
                state,
                UiText::CouldNotStartTranslation,
                &[("error", &error.to_string())],
            ),
        );
    } else {
        set_indicator_status(settings, state_text(state, UiText::TranslatingNow));
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={request_id} stage=dispatched"
        ));
    }
}

fn show_selection_translation_preview(
    request_id: RequestId,
    target: TargetSnapshot,
    source_text: &str,
    translated_text: &str,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    final_update: bool,
) {
    show_translation_preview_at(
        request_id,
        Some(TranslationPreviewAnchor::Target(target)),
        source_text,
        translated_text,
        None,
        translation_previews,
        final_update,
    );
}

fn show_screen_translation_preview(
    request_id: RequestId,
    anchor: PhysicalRect,
    source_text: &str,
    translated_text: &str,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    final_update: bool,
) {
    show_translation_preview_at(
        request_id,
        Some(TranslationPreviewAnchor::ScreenRegion(anchor)),
        source_text,
        translated_text,
        None,
        translation_previews,
        final_update,
    );
}

#[cfg(feature = "screen-translation")]
fn retry_screen_translation(window_handle: u64, runtime: &RuntimeUi) {
    retranslate_screen_result(window_handle, ScreenRetranslation::Unfinished, runtime);
}

#[cfg(feature = "screen-translation")]
fn change_screen_translation_language(window_handle: u64, code: &str, runtime: &RuntimeUi) {
    let target = if code.is_empty() {
        None
    } else {
        let Some(language) = TranslationLanguage::from_code(code) else {
            return;
        };
        Some(language)
    };
    retranslate_screen_result(
        window_handle,
        ScreenRetranslation::NewTarget(target),
        runtime,
    );
}

#[cfg(feature = "screen-translation")]
#[derive(Clone, Copy)]
enum ScreenRetranslation {
    Unfinished,
    NewTarget(Option<TranslationLanguage>),
}

#[cfg(feature = "screen-translation")]
fn retranslate_screen_result(window_handle: u64, kind: ScreenRetranslation, runtime: &RuntimeUi) {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_by_handle(window_handle);
    let Some(slot) = slot else {
        return;
    };
    if slot.window.get_screen_translating()
        || slot.window.get_screen_editor_visible()
        || slot.window.get_screen_saving_file()
    {
        return;
    }
    set_screen_action_notice(&slot.window, "");
    let old_id = slot.request_id();
    let (snapshot, direction, requested_target) = {
        let coordinator = runtime.screen_translation.borrow();
        (
            coordinator.finished_snapshot(old_id),
            coordinator.language_direction(old_id),
            coordinator.requested_target(old_id),
        )
    };
    let Ok(snapshot) = snapshot else {
        return;
    };
    let source = direction.map(|direction| direction.source_language);
    let current_target = direction.map(|direction| direction.target_language);
    let started = unix_ms();
    let (attempt, target) = match kind {
        ScreenRetranslation::Unfinished => (
            runtime
                .screen_translation
                .borrow_mut()
                .begin_retry(old_id, snapshot.revision, started),
            current_target.or(requested_target),
        ),
        ScreenRetranslation::NewTarget(target) => {
            if target.is_some() && target == source {
                return;
            }
            if target.is_some() && target == current_target {
                set_default_screen_target(target, runtime);
                return;
            }
            let attempt = runtime
                .screen_translation
                .borrow_mut()
                .begin_language_change(old_id, snapshot.revision, target, started);
            if attempt.is_ok() {
                set_default_screen_target(target, runtime);
            }
            (attempt, target)
        }
    };
    let (request_id, anchor) = match attempt {
        Ok(attempt) => attempt,
        Err(DocumentError::PixelsExpired) if matches!(kind, ScreenRetranslation::Unfinished) => {
            invalidate_screen_result_pixels(old_id, runtime);
            return;
        }
        Err(error) => {
            let message = if error == DocumentError::TranslationInProgress {
                state_text(&runtime.state, UiText::ScreenTranslationBusy)
            } else {
                state_text(&runtime.state, UiText::TranslationFailedTryAgain)
            };
            slot.window.set_screen_translation_notice(message.into());
            let _ = present_screen_result(&slot, snapshot.crop_rect);
            return;
        }
    };
    if matches!(kind, ScreenRetranslation::NewTarget(_))
        && let Some(store) = &runtime.screenshot_store
    {
        store.register_capture(request_id);
    }
    start_screen_result_replacement(
        &slot,
        ScreenTranslationRequest {
            request_id,
            anchor,
            request_started_unix_ms: started,
            source_language: source,
            target_language: target,
        },
        None,
        "translation_retry",
        runtime,
    );
}

#[cfg(feature = "screen-translation")]
fn start_screen_result_replacement(
    slot: &screen_result_window::ScreenResultWindowSlot,
    request: ScreenTranslationRequest,
    selected_block: Option<&rust_protocol::ScreenBlockId>,
    reason: &str,
    runtime: &RuntimeUi,
) {
    let old_id = slot.request_id();
    let request_id = request.request_id;
    let anchor = request.anchor;
    let view = slot.replacement_view();
    let next = runtime
        .screen_translation
        .borrow()
        .display_snapshot(request_id);
    let prepared = next
        .map_err(|error| format!("replacement snapshot unavailable: {error:?}"))
        .and_then(|snapshot| {
            let previous_compact = runtime.translation_previews.borrow().current_request;
            let next_slot = create_screen_result_window(request_id, previous_compact)?;
            next_slot.inherit_view(&view);
            runtime.screen_result_windows.borrow_mut().start_handoff(
                slot,
                &next_slot,
                slot.is_presented(),
            );
            update_screen_result_surface(&next_slot, anchor, &snapshot, true, runtime, || {
                next_slot.restore_selection_and_scroll(
                    &view,
                    selected_block.map(rust_protocol::ScreenBlockId::as_str),
                );
            })
        });
    if let Err(error) = prepared {
        runtime
            .screen_result_windows
            .borrow_mut()
            .retire(old_id, reason);
        fail_screen_result_presentation(request_id, anchor, &error, runtime);
    }
    let dispatched = begin_screen_translation(request, runtime);
    rust_app_core::diagnostics::log_line(&format!(
        "screen_translation request={request_id} stage=retry reason={reason} previous_request={old_id} dispatched={dispatched}"
    ));
}

#[cfg(feature = "screen-translation")]
fn set_default_screen_target(target: Option<TranslationLanguage>, runtime: &RuntimeUi) {
    let mut state = runtime.state.borrow_mut();
    if state.screen_translation_target_language != target {
        state.screen_translation_target_language = target;
        if let Err(error) = save_settings(&state) {
            set_status_problem(&runtime.settings, &error.to_string());
        }
    }
}

#[cfg(feature = "screen-translation")]
fn should_save_failed_screen_result(
    snapshot: &screen_result::ScreenResultSnapshot,
    has_direction: bool,
) -> bool {
    snapshot.unavailable_provider.is_some()
        || has_direction
        || snapshot
            .blocks
            .iter()
            .any(|row| row.copyable_translation().is_some())
}

#[cfg(feature = "screen-translation")]
fn show_screen_translation_error(
    request_id: RequestId,
    anchor: PhysicalRect,
    message: &str,
    runtime: &RuntimeUi,
) {
    let slot = runtime
        .screen_result_windows
        .borrow()
        .slot_for_request(request_id);
    let (terminal, direction, can_retry) = {
        let coordinator = runtime.screen_translation.borrow();
        let terminal = if coordinator.is_active_work_request(request_id) {
            None
        } else {
            coordinator.finished_snapshot(request_id).ok()
        };
        (
            terminal,
            coordinator.language_direction(request_id),
            coordinator.can_retry(request_id),
        )
    };
    if slot
        .as_ref()
        .is_none_or(|slot| slot.window.get_screen_translating())
        && let Some(snapshot) = terminal.as_ref()
        && should_save_failed_screen_result(snapshot, direction.is_some())
    {
        persist_completed_screen_snapshot(snapshot, direction, runtime);
    }
    if let Some(slot) = slot {
        if slot.window.get_screen_translating()
            && let Some(snapshot) = terminal.as_ref()
        {
            if let Err(error) =
                apply_screen_image_snapshot(&slot, snapshot, false, can_retry, message.into())
            {
                fail_screen_result_presentation(request_id, anchor, &error, runtime);
                return;
            }
        } else {
            slot.window.set_screen_translation_notice(message.into());
        }
        slot.window.set_screen_translating(false);
        screen_result_view::apply_route_capabilities(
            &slot.window,
            terminal
                .as_ref()
                .and_then(|snapshot| snapshot.route_capabilities),
        );
        slot.window.set_pin_enabled(terminal.is_some());
        slot.window
            .set_screen_translation_retry_enabled(terminal.is_some() && can_retry);
        sync_screen_languages(
            &slot.window,
            request_id,
            runtime,
            terminal
                .as_ref()
                .is_some_and(|snapshot| snapshot.source_uncertain),
        );
        if let Err(error) = present_screen_result(&slot, anchor) {
            fail_screen_result_presentation(request_id, anchor, &error, runtime);
            return;
        }
    } else {
        if runtime
            .translation_previews
            .borrow()
            .slot_for_request(request_id)
            .is_none()
        {
            runtime
                .translation_previews
                .borrow_mut()
                .reserve_current(request_id);
        }
        let source = runtime
            .screen_translation
            .borrow()
            .source_text(request_id)
            .unwrap_or_default();
        show_screen_translation_preview(
            request_id,
            anchor,
            &source,
            message,
            &runtime.translation_previews,
            true,
        );
    }
    set_status_problem(&runtime.settings, message);
}

#[cfg(feature = "screen-translation")]
fn fail_screen_result_presentation(
    request_id: RequestId,
    anchor: PhysicalRect,
    error: &str,
    runtime: &RuntimeUi,
) {
    runtime
        .screen_result_windows
        .borrow_mut()
        .retire(request_id, "presentation_failed");
    rust_app_core::diagnostics::log_line(&format!(
        "screen_translation request={request_id} stage=result_present result=failed error={error}"
    ));
    show_screen_translation_error(
        request_id,
        anchor,
        state_text(&runtime.state, UiText::TranslationFailedTryAgain),
        runtime,
    );
}

#[cfg(feature = "screen-translation")]
fn show_screen_image_result(
    request_id: RequestId,
    anchor: PhysicalRect,
    snapshot: &screen_result::ScreenResultSnapshot,
    translating: bool,
    runtime: &RuntimeUi,
) {
    let slot =
        match get_or_create_screen_result_slot(&runtime.screen_result_windows, request_id, || {
            let previous_compact = runtime.translation_previews.borrow().current_request;
            create_screen_result_window(request_id, previous_compact)
        }) {
            Ok(slot) => slot,
            Err(error) => {
                fail_screen_result_presentation(request_id, anchor, &error, runtime);
                return;
            }
        };
    if let Err(error) =
        update_screen_result_surface(&slot, anchor, snapshot, translating, runtime, || {})
    {
        fail_screen_result_presentation(request_id, anchor, &error, runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn update_screen_result_surface(
    slot: &screen_result_window::ScreenResultWindowSlot,
    anchor: PhysicalRect,
    snapshot: &screen_result::ScreenResultSnapshot,
    translating: bool,
    runtime: &RuntimeUi,
    after_layout: impl FnOnce(),
) -> Result<(), String> {
    let request_id = slot.request_id();
    sync_screen_languages(
        &slot.window,
        request_id,
        runtime,
        !translating && snapshot.source_uncertain,
    );
    let can_retry = runtime.screen_translation.borrow().can_retry(request_id);
    let notice = screen_result_provider_notice(snapshot, translating, || {
        active_locale(runtime.state.borrow().ui_locale)
    });
    apply_screen_image_snapshot(slot, snapshot, translating, can_retry, notice)?;
    after_layout();
    present_screen_result(slot, anchor)?;
    #[cfg(all(feature = "inspect", windows))]
    if let Some(probe) = runtime.screen_replay.as_ref() {
        probe.borrow_mut().observe_result_window(slot);
    }
    Ok(())
}

#[cfg(feature = "screen-translation")]
fn sync_screen_languages(
    window: &ScreenTranslationWindow,
    request_id: RequestId,
    runtime: &RuntimeUi,
    source_uncertain: bool,
) {
    use slint::Model;

    let (direction, requested_target) = {
        let coordinator = runtime.screen_translation.borrow();
        (
            coordinator.language_direction(request_id),
            coordinator.requested_target(request_id),
        )
    };
    let source = direction.map(|direction| direction.source_language);
    let target = direction
        .map(|direction| direction.target_language)
        .or(requested_target);
    let source_label = source.map_or_else(String::new, |language| {
        screen_source_language_label(language, source_uncertain)
    });
    let target_code = target.map_or("", TranslationLanguage::code);
    let auto_label = state_text(&runtime.state, UiText::AutoDetect);
    if window.get_screen_source_language_label().as_str() == source_label
        && window.get_screen_target_language_code().as_str() == target_code
        && window
            .get_screen_target_language_options()
            .row_data(0)
            .is_some_and(|option| option.label.as_str() == auto_label)
    {
        return;
    }
    let mut options = vec![MenuOption {
        label: auto_label.into(),
        ..Default::default()
    }];
    let mut target_index = 0;
    for language in TranslationLanguage::ALL {
        if source == Some(language) {
            continue;
        }
        if target == Some(language) {
            target_index = options.len() as i32;
        }
        options.push(MenuOption {
            value: language.code().into(),
            label: state_text(
                &runtime.state,
                settings_view::translation_language_text(language),
            )
            .into(),
            ..Default::default()
        });
    }
    window.set_screen_source_language_label(source_label.into());
    window.set_screen_target_language_code(target_code.into());
    window.set_screen_target_language_index(target_index);
    window.set_screen_target_language_options(slint::ModelRc::new(slint::VecModel::from(options)));
}

#[cfg(feature = "screen-translation")]
fn screen_source_language_label(language: TranslationLanguage, uncertain: bool) -> String {
    let mut label = language.code().to_ascii_uppercase();
    if uncertain {
        label.push('?');
    }
    label
}

#[cfg(feature = "screen-translation")]
fn screen_result_provider_notice(
    snapshot: &screen_result::ScreenResultSnapshot,
    translating: bool,
    locale: impl FnOnce() -> UiLocale,
) -> slint::SharedString {
    snapshot
        .unavailable_provider
        .filter(|_| !translating)
        .map_or_else(slint::SharedString::default, |provider| {
            provider.message(locale()).into()
        })
}

#[cfg(feature = "screen-translation")]
fn apply_screen_image_snapshot(
    slot: &screen_result_window::ScreenResultWindowSlot,
    snapshot: &screen_result::ScreenResultSnapshot,
    translating: bool,
    can_retry: bool,
    notice: slint::SharedString,
) -> Result<(), String> {
    let window = &slot.window;
    // Keep the existing footer throughout a synchronous snapshot update.
    window.set_screen_notice_height_floor(window.get_screen_notice_height());
    window.set_pin_enabled(!translating);
    window.set_screen_saved(false);
    window.set_screen_save_error(false);
    window.invoke_screen_keep_scroll_at_notice_change();
    window.set_screen_translation_notice(notice);
    window.set_screen_translating(translating);
    window.set_screen_translation_retry_enabled(can_retry && !translating);
    let result = slot.apply_snapshot(snapshot);
    window.set_screen_notice_height_floor(0.0);
    result
}

#[cfg(feature = "screen-translation")]
fn completed_screen_result_snapshot(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    request_id: RequestId,
) -> Result<
    (
        screen_result::ScreenResultSnapshot,
        TranslationLanguage,
        TranslationLanguage,
    ),
    DocumentError,
> {
    let mut coordinator = coordinator.borrow_mut();
    coordinator.complete(request_id);
    coordinator.result_snapshot(request_id)
}

#[cfg(feature = "screen-translation")]
fn refresh_screen_partial(request_id: RequestId, runtime: &RuntimeUi) {
    let result = {
        let coordinator = runtime.screen_translation.borrow();
        if !coordinator.is_active_work_request(request_id) {
            return;
        }
        coordinator
            .anchor(request_id)
            .zip(coordinator.partial_result_snapshot(request_id).ok())
    };
    if let Some((anchor, snapshot)) = result {
        show_screen_image_result(request_id, anchor, &snapshot, true, runtime);
    }
}

#[cfg(feature = "screen-translation")]
fn schedule_screen_snapshot_checkpoint(request_id: RequestId, runtime: &RuntimeUi) {
    if !runtime.state.borrow().screenshot_retention_enabled {
        return;
    }
    let Some(store) = runtime.screenshot_store.as_ref().map(Arc::clone) else {
        return;
    };
    let coordinator = Rc::clone(&runtime.screen_translation);
    let delay = coordinator.borrow_mut().schedule_checkpoint(request_id);
    let Some(delay) = delay else {
        return;
    };
    let io = Rc::downgrade(&runtime.screen_snapshot_io);
    Timer::single_shot(delay, move || {
        let checkpoint = coordinator
            .borrow_mut()
            .take_checkpoint(request_id, unix_ms());
        if let (Some(checkpoint), Some(io)) = (checkpoint, io.upgrade()) {
            io.persist_checkpoint(store, checkpoint);
        }
    });
}

#[cfg(feature = "screen-translation")]
fn persist_completed_screen_snapshot(
    snapshot: &screen_result::ScreenResultSnapshot,
    direction: Option<rust_protocol::ScreenTranslationDirection>,
    runtime: &RuntimeUi,
) {
    if let Some(store) = &runtime.screenshot_store {
        let requested_target = runtime
            .screen_translation
            .borrow()
            .requested_target(snapshot.request_id);
        runtime.screen_snapshot_io.persist_completed(
            Arc::clone(store),
            snapshot.clone(),
            direction,
            requested_target,
        );
    }
}

#[derive(Clone, Copy)]
enum TranslationPreviewAnchor {
    Target(TargetSnapshot),
    ScreenRegion(PhysicalRect),
}

fn show_translation_preview_at(
    request_id: RequestId,
    anchor: Option<TranslationPreviewAnchor>,
    source_text: &str,
    translated_text: &str,
    values_warning: Option<&str>,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    final_update: bool,
) {
    let existing = translation_previews.borrow().slot_for_request(request_id);
    let (slot, anchor, detached) = match existing {
        Some(slot) => (slot, anchor, false),
        None if values_warning.is_some()
            && matches!(anchor, Some(TranslationPreviewAnchor::Target(_))) =>
        {
            // Auto-delivery had no reservation, or a later selection or
            // screen capture owns the shared slot. Keep this review separate.
            let blur_radius = translation_previews.borrow().blur_radius;
            match create_translation_preview_slot(blur_radius) {
                Ok(slot) => (slot, None, true),
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "translation_preview request={request_id} review=create_failed error={error}"
                    ));
                    return;
                }
            }
        }
        None => {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_preview request={request_id} update=ignored reason=superseded"
            ));
            return;
        }
    };
    let preview = &slot.preview;
    let translation_preview_presenter = &slot.presenter;
    let request_id_text = request_id.to_string();
    let first_show = preview.get_request_id().as_str() != request_id_text;
    if first_show
        && (!preview.get_request_id().is_empty()
            || translation_preview_presenter.has_active_presentation())
    {
        // A new request can reuse the current slot after a terminal capture
        // failure. The old preview is still Presented even if its screen
        // coordinator no longer has an anchor, so park it before preparing
        // the new content.
        retire_translation_preview(&slot, "superseded_request");
    }
    preview.set_model_offer_visible(false);
    preview.set_model_offer_action("".into());
    preview.set_values_review(values_warning.is_some());
    preview.set_notice(values_warning.unwrap_or_default().into());
    preview.set_pin_enabled(final_update);
    preview.set_processing(!final_update);
    if first_show {
        preview.set_request_id(request_id_text.into());
        match anchor {
            Some(TranslationPreviewAnchor::ScreenRegion(rect)) => {
                preview.set_screen_anchor_active(true);
                preview.set_screen_anchor_x(rect.x);
                preview.set_screen_anchor_y(rect.y);
                preview.set_screen_anchor_width(i32::try_from(rect.width).unwrap_or(i32::MAX));
                preview.set_screen_anchor_height(i32::try_from(rect.height).unwrap_or(i32::MAX));
            }
            Some(TranslationPreviewAnchor::Target(_)) | None => {
                preview.set_screen_anchor_active(false)
            }
        }
        preview.set_original_card_height(adaptive_text_panel_height(
            source_text,
            48,
            2,
            7,
            17.0,
            28.0,
        ));
        preview.set_pinned(false);
        if let Err(error) = configure_slint_translation_resize(preview, false) {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_preview resize_state=failed pinned=false reason=first_show error={error}"
            ));
        }
        preview.set_live_glass(false);
        if let Some(handle) = slint_window_handle(preview.window()) {
            let _ = rust_platform_windows::disable_translation_live_backdrop(handle);
        }
    }
    update_translation_preview_content(
        preview,
        translation_preview_presenter,
        source_text,
        translated_text,
    );
    if detached {
        translation_previews
            .borrow_mut()
            .detached
            .push(slot.clone());
        precreate_translation_preview(&slot);
        return;
    }
    if first_show {
        preview.set_prepared(false);
        preview.invoke_reset_scroll();
        if slot.attached.get()
            && let Err(error) =
                present_translation_preview(preview, translation_preview_presenter, anchor)
        {
            preview.set_request_id("".into());
            rust_app_core::diagnostics::log_line(&format!(
                "translation_preview_overlay transition=failed stage=present error={error}"
            ));
        }
    } else if !translation_preview_presenter.has_active_presentation() && slot.attached.get() {
        // A frame timeout parks the current request. Its final text or error
        // must start a new presentation instead of refreshing a hidden card.
        preview.set_prepared(false);
        if let Err(error) =
            present_translation_preview(preview, translation_preview_presenter, anchor)
        {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_preview_overlay transition=failed stage=recover request={request_id} error={error}"
            ));
        }
    } else if final_update && let Some(handle) = slint_window_handle(preview.window()) {
        match translation_preview_presenter.begin_refresh() {
            Ok(ticket) => {
                refresh_cloaked_translation_backdrop(preview, handle);
                if let Err(error) =
                    translation_preview_presenter.await_frame(preview.window(), ticket)
                {
                    preview.set_prepared(false);
                    translation_preview_presenter.abort_prepare(
                        preview.window(),
                        ticket,
                        "refresh_frame",
                        &error,
                    );
                }
            }
            // Still on its way to the screen. `content_changed` above has
            // already re-armed the frame the show is waiting for — taking back
            // a queued reveal if one had been scheduled for the partial — so the
            // presentation in flight will land on the final text. This used to
            // be `if let Ok`, which threw the error away and left the window to
            // be revealed with whatever it had.
            Err(reason) => rust_app_core::diagnostics::log_line(&format!(
                "translation_preview_overlay update=folded_into_pending request={request_id} \
                 final_len={} reason={reason}",
                translated_text.chars().count()
            )),
        }
    }
}

fn present_translation_preview(
    preview: &TranslationPreview,
    presenter: &OverlayPresenter,
    anchor: Option<TranslationPreviewAnchor>,
) -> Result<(), String> {
    let ticket = presenter.begin_prepare()?;
    let handle = slint_window_handle(preview.window())
        .ok_or_else(|| "native translation-preview HWND is unavailable".to_owned())?;
    // Placed by the text it is translating, not by the pointer. The snapshot
    // was already here, used only to hand focus back; it also knows which
    // screen the user is looking at, which is the thing the placement was
    // guessing at and getting wrong across monitors.
    let placed = match anchor {
        Some(TranslationPreviewAnchor::Target(target)) => {
            rust_platform_windows::configure_translation_window_for_target(
                handle,
                target.window_handle,
                target.thread_id,
                target
                    .selection_rect
                    .map(|rect| (rect.left, rect.top, rect.right, rect.bottom)),
                target.pointer.map(|point| (point.x, point.y)),
            )
        }
        Some(TranslationPreviewAnchor::ScreenRegion(rect)) => {
            let right = i64::from(rect.x)
                .saturating_add(i64::from(rect.width))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let bottom = i64::from(rect.y)
                .saturating_add(i64::from(rect.height))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            rust_platform_windows::position_screen_result_window_for_region(
                handle,
                (rect.x, rect.y, right, bottom),
            )
        }
        None => rust_platform_windows::configure_translation_window(handle),
    };
    if let Err(error) = placed {
        presenter.abort_prepare(preview.window(), ticket, "configure", &error);
        return Err(error);
    }
    refresh_cloaked_translation_backdrop(preview, handle);
    preview.set_prepared(true);
    if let Err(error) = presenter.await_frame(preview.window(), ticket) {
        preview.set_prepared(false);
        presenter.abort_prepare(preview.window(), ticket, "await_frame", &error);
        return Err(error);
    }
    if let Some(TranslationPreviewAnchor::Target(target)) = anchor
        && let Err(error) = rust_platform_windows::restore_target_if_our_action_window_activated(
            target.window_handle,
        )
    {
        rust_app_core::diagnostics::log_line(&format!(
            "translation_preview target_restore=failed error={error}"
        ));
    }
    Ok(())
}

fn initialize_speech_worker(
    workers: &Workers,
    state: &AppState,
) -> Result<(), rust_app_core::worker_stream::SendError> {
    workers.begin_worker_startup(WorkerKind::Speech);
    workers.speech.send(&SpeechWorkerCommand::Initialize {
        selected_model_id: state.selected_model_id.clone(),
        output_mode: state.output_mode,
        dictation_language: state.dictation_language,
        history_enabled: state.history_enabled,
        fast_release_previews: state.fast_release_previews,
        prepare_local_model: state.local_speech_enabled(),
    })?;
    workers
        .speech
        .send(&SpeechWorkerCommand::SetDictationWords {
            words: state.dictation_words.clone(),
        })?;
    workers
        .speech
        .send(&SpeechWorkerCommand::SetFillerCleanup {
            level: state.filler_cleanup,
        })?;
    if !state.transcription_chain.is_empty() {
        workers
            .speech
            .send(&SpeechWorkerCommand::SetTranscriptionProviders {
                providers: state.transcription_chain.clone(),
            })?;
    }
    workers
        .speech
        .send(&SpeechWorkerCommand::GetTranscriptionProviders)
}

fn initialize_translation_worker(
    workers: &Workers,
    state: &AppState,
    defer_local_prepare: bool,
) -> Result<(), rust_app_core::worker_stream::SendError> {
    workers.begin_worker_startup(WorkerKind::Translation);
    workers
        .translation
        .send(&TranslationWorkerCommand::Initialize {
            selected_catalog_id: state.selected_translation_model_id.clone(),
            selected_tier: state.selected_translation_tier,
            keep_warm: state.translation_keep_warm,
            history_enabled: state.history_enabled,
            prepare_local_model: state.local_translation_enabled(),
            defer_local_prepare,
        })?;
    if !state.translation_chain.is_empty() {
        workers
            .translation
            .send(&TranslationWorkerCommand::SetTranslationProviders {
                providers: state.translation_chain.clone(),
            })?;
    }
    workers
        .translation
        .send(&TranslationWorkerCommand::SetRewriteProviders {
            providers: state.rewrite_chain.clone(),
        })?;
    workers
        .translation
        .send(&TranslationWorkerCommand::GetTranslationProviders)
}

fn select_translation_model(
    workers: &Workers,
    state: &Rc<RefCell<AppState>>,
    catalog_id: String,
    keep_warm: bool,
) -> Result<(), rust_app_core::worker_stream::SendError> {
    workers
        .translation
        .send(&TranslationWorkerCommand::SelectModel {
            catalog_id,
            keep_warm,
        })?;
    let mut state = state.borrow_mut();
    if state.translation_prepare_deferred {
        state.translation_reload_on_next_use = false;
    }
    Ok(())
}

fn fallback_and_initialize_speech(
    settings: &slint::Weak<SettingsWindow>,
    recording_overlays: &RecordingOverlays,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    reason: &str,
) -> Result<SpeechBackend, String> {
    let backend = workers.fallback_speech_backend(reason)?;
    // The recording was in the process that has just been replaced.
    if let Some(session_id) = state.borrow_mut().end_active_dictation() {
        rust_app_core::diagnostics::log_line(&format!(
            "transcription result=failed session={session_id} code=speech_backend_replaced"
        ));
        indicator_animation.borrow_mut().stop();
        recording_overlays.retire_all("speech_backend_replaced");
    }
    let initialization = {
        let mut state = state.borrow_mut();
        state.forget_speech_worker();
        state.speech_backend_active = Some(backend);
        initialize_speech_worker(workers, &state)
    };
    sync_models(settings, state);
    files_view::sync(settings, state);
    sync_action_settings(settings, state);
    initialization.map_err(|error| error.to_string())?;
    Ok(backend)
}

/// Drop frames from earlier sessions, including one still queued when dictation ended.
fn apply_audio_level(
    session_id: SessionId,
    peak: f32,
    spectrum: Vec<f32>,
    state: &Rc<RefCell<AppState>>,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
) {
    if state.borrow().registry.active_session() != Some(session_id) {
        return;
    }
    indicator_animation
        .borrow_mut()
        .set_microphone_signal(peak, &spectrum);
}

fn handle_speech_install_terminal_event(
    event: &SpeechWorkerEvent,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) -> bool {
    let SpeechWorkerEvent::ModelInstallFailed {
        catalog_id,
        request_id,
        cancelled,
        message,
    } = event
    else {
        return false;
    };
    let (selected_failed, status) = {
        let mut app = state.borrow_mut();
        if app
            .speech_install_attempt
            .take_if(|attempt| {
                attempt.catalog_id == *catalog_id && attempt.request_id == *request_id
            })
            .is_none()
        {
            return false;
        }
        app.downloads.remove(catalog_id);
        let failure = SpeechInstallFailure {
            catalog_id: catalog_id.clone(),
            cancelled: *cancelled,
            did_not_start: false,
            message: message.clone(),
        };
        let status = failure.status(active_locale(app.ui_locale));
        let selected = *catalog_id == app.selected_model_id;
        if selected && app.local_speech_enabled() && !app.speech_ready {
            app.speech_install_failure = Some(failure);
        }
        (
            selected && app.selected_speech_install_failure().is_some(),
            status,
        )
    };
    rust_app_core::diagnostics::log_line(&format!(
        "speech_model install_finished request={request_id} model={catalog_id} cancelled={cancelled} message={message}"
    ));
    sync_models(settings, state);
    if selected_failed {
        set_runtime_status(settings, state_text(state, UiText::NotReady));
    }
    if *cancelled {
        set_indicator_status(settings, &status);
    } else {
        set_status_problem(settings, &status);
    }
    true
}

/// A model without another place to run. Dictation would otherwise go on saying
/// that it is being prepared.
fn show_speech_model_load_failure(
    message: String,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    rust_app_core::diagnostics::log_line(&format!("speech_model load=failed message={message}"));
    let status = {
        let mut app = state.borrow_mut();
        let failed = app.speech_loading_model_id.take();
        if failed.is_some_and(|failed| failed != app.selected_model_id) {
            // The user has chosen another model since. That one comes next.
            return;
        }
        app.speech_ready = false;
        let failure = SpeechInstallFailure {
            catalog_id: app.selected_model_id.clone(),
            cancelled: false,
            did_not_start: true,
            message,
        };
        let status = failure.status(active_locale(app.ui_locale));
        app.speech_install_failure = Some(failure);
        status
    };
    sync_models(settings, state);
    if state.borrow().selected_speech_install_failure().is_some() {
        set_runtime_status(settings, state_text(state, UiText::NotReady));
    }
    set_status_problem(settings, &status);
}

fn handle_speech_event(
    event: SpeechWorkerEvent,
    settings: &slint::Weak<SettingsWindow>,
    recording_overlays: &RecordingOverlays,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    indicator_animation: &Rc<RefCell<IndicatorAnimation>>,
) {
    match event {
        SpeechWorkerEvent::Ready {
            protocol_version,
            selected_model_id,
            models,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let mut state = state.borrow_mut();
                let locale = active_locale(state.ui_locale);
                state.speech_worker_ready = false;
                state.speech_ready = false;
                drop(state);
                set_runtime_status(settings, text(locale, UiText::WorkerMismatch));
                set_indicator_status(settings, text(locale, UiText::SpeechProtocolMismatch));
                return;
            }
            {
                let mut state = state.borrow_mut();
                state.speech_worker_ready = true;
                state.speech_install_attempt = None;
                state.speech_install_failure = None;
                state.selected_model_id = selected_model_id;
                state.apply_speech_inventory(models);
                state.speech_inventory_check = Some(SpeechInventoryCheck::Pending);
            }
            sync_models(settings, state);
            if state.borrow().speech_path_ready() {
                settings_view::sync_idle_status(settings, state);
            } else if state.borrow().local_speech_enabled() {
                set_runtime_status(settings, state_text(state, UiText::PreparingModel));
                set_indicator_status(settings, state_text(state, UiText::LoadingSpeechEngine));
            } else {
                set_runtime_status(settings, state_text(state, UiText::CloudSpeechReady));
                set_indicator_status(
                    settings,
                    state_text(state, UiText::CloudSpeechLocalDisabled),
                );
            }
            sync_action_settings(settings, state);
            let _ = workers.speech.send(&SpeechWorkerCommand::GetHistory {
                limit: HISTORY_LIMIT,
            });
        }
        SpeechWorkerEvent::ModelInventory { models } => {
            state.borrow_mut().apply_speech_inventory(models);
            sync_models(settings, state);
            settings_view::sync_idle_status(settings, state);
        }
        SpeechWorkerEvent::ModelInventoryFailed { message } => {
            rust_app_core::diagnostics::log_line(&format!(
                "speech_model inventory=failed error={message}"
            ));
            state.borrow_mut().speech_inventory_check = Some(SpeechInventoryCheck::Failed);
            sync_models(settings, state);
            settings_view::sync_idle_status(settings, state);
        }
        SpeechWorkerEvent::ModelInstallStarted {
            catalog_id,
            request_id,
        } => {
            let preparing_selected_model = {
                let mut app = state.borrow_mut();
                let preparing = app.selected_model_id == catalog_id
                    && app.local_speech_enabled()
                    && app.speech_waits_for_local();
                app.begin_speech_model_install(catalog_id, request_id);
                preparing
            };
            sync_models(settings, state);
            if preparing_selected_model {
                set_runtime_status(settings, state_text(state, UiText::PreparingModel));
                set_indicator_status(
                    settings,
                    state_text(state, UiText::OverviewSpeechInstalling),
                );
            }
        }
        event @ SpeechWorkerEvent::ModelInstallFailed { .. } => {
            handle_speech_install_terminal_event(&event, settings, state);
        }
        SpeechWorkerEvent::ModelDownloadProgress {
            catalog_id,
            downloaded_bytes,
            total_bytes,
        } => {
            if state
                .borrow()
                .speech_install_for(&catalog_id)
                .is_some_and(|attempt| attempt.cancelling)
            {
                return;
            }
            // The row this belongs to can show it, which is where a progress
            // figure is actually useful. Reporting it only as a status line
            // left the list saying "Not installed" about a file that was
            // halfway down the wire.
            state.borrow_mut().downloads.insert(
                catalog_id.clone(),
                settings_projection::Download {
                    downloaded_bytes,
                    total_bytes,
                },
            );
            sync_models(settings, state);
            let selected_local_download = {
                let app = state.borrow();
                catalog_id == app.selected_model_id && app.speech_waits_for_local()
            };
            if selected_local_download {
                set_runtime_status(settings, state_text(state, UiText::PreparingModel));
            }
            set_indicator_status(
                settings,
                &state_message(state, UiText::InstallingModel, &[("model", &catalog_id)]),
            );
        }
        SpeechWorkerEvent::ModelInstalled { catalog_id, .. } => {
            finish_download(state, &catalog_id);
            {
                let mut state = state.borrow_mut();
                state
                    .speech_install_attempt
                    .take_if(|attempt| attempt.catalog_id == catalog_id);
                if let Some(model) = state
                    .models
                    .iter_mut()
                    .find(|model| model.catalog_id == catalog_id)
                {
                    model.installed = true;
                }
            }
            sync_models(settings, state);
            settings_view::sync_idle_status(settings, state);
        }
        SpeechWorkerEvent::LocalModelState { catalog_id, loaded } => {
            {
                let mut app = state.borrow_mut();
                app.speech_loaded_model_id = loaded.then_some(catalog_id).flatten();
                let selected_is_loaded = app.speech_loaded_model_id.as_deref()
                    == Some(app.selected_model_id.as_str())
                    && app.local_speech_enabled();
                app.speech_ready &= selected_is_loaded;
                app.speech_unloading = false;
                if app.speech_ready {
                    app.speech_reload_on_next_use = false;
                }
            }
            sync_models(settings, state);
            sync_action_settings(settings, state);
        }
        SpeechWorkerEvent::ModelRemoved {
            catalog_id,
            removed_bytes,
            models,
        } => {
            {
                let mut app = state.borrow_mut();
                app.removing_models.remove(&catalog_id);
                if models.is_empty() {
                    if let Some(model) = app
                        .models
                        .iter_mut()
                        .find(|row| row.catalog_id == catalog_id)
                    {
                        model.installed = false;
                    }
                } else {
                    app.apply_speech_inventory(models);
                }
                if app.speech_loaded_model_id.as_deref() == Some(catalog_id.as_str()) {
                    app.speech_loaded_model_id = None;
                    app.speech_ready = false;
                    app.speech_reload_on_next_use = false;
                    app.speech_unloading = false;
                }
            }
            sync_models(settings, state);
            sync_action_settings(settings, state);
            let size = settings_projection::human_size(removed_bytes);
            set_indicator_status(
                settings,
                &state_message(state, UiText::ModelFilesRemoved, &[("size", &size)]),
            );
        }
        SpeechWorkerEvent::ModelPrepareStarted { catalog_id } => {
            state.borrow_mut().speech_loading_model_id = Some(catalog_id);
        }
        SpeechWorkerEvent::FileTranscriptionAdvanced {
            request_id,
            position_ms,
            duration_ms,
        } => files_view::advanced(request_id, position_ms, duration_ms, settings, state),
        SpeechWorkerEvent::FileTranscribed {
            request_id,
            duration_ms,
            complete,
            segments,
            ..
        } => files_view::completed(request_id, duration_ms, complete, segments, settings, state),
        SpeechWorkerEvent::FileTranscriptionFailed {
            request_id,
            failure,
            message,
        } => files_view::failed(request_id, failure, &message, settings, state),
        SpeechWorkerEvent::ModelReady {
            catalog_id,
            backend,
            load_duration_ms,
            warmup_duration_ms,
            ..
        } => {
            finish_download(state, &catalog_id);
            let current_local_model = {
                let app = state.borrow();
                app.local_speech_enabled() && app.selected_model_id == catalog_id
            };
            if !current_local_model {
                {
                    let mut state = state.borrow_mut();
                    if let Some(model) = state
                        .models
                        .iter_mut()
                        .find(|model| model.catalog_id == catalog_id)
                    {
                        model.installed = true;
                    }
                }
                sync_models(settings, state);
                sync_action_settings(settings, state);
                rust_app_core::diagnostics::log_line(&format!(
                    "speech_model state=stale_ready_ignored model={catalog_id}"
                ));
                return;
            }
            let active = match workers.mark_speech_backend_ready(&backend) {
                Ok(active) => active,
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "speech_backend verification=failed error={error}"
                    ));
                    match fallback_and_initialize_speech(
                        settings,
                        recording_overlays,
                        indicator_animation,
                        state,
                        workers,
                        "reported_backend_mismatch",
                    ) {
                        Ok(fallback) => {
                            set_runtime_status(
                                settings,
                                state_text(state, UiText::CheckingFallback),
                            );
                            set_indicator_status(
                                settings,
                                &state_message(
                                    state,
                                    UiText::BackendFallback,
                                    &[("backend", fallback.display_name())],
                                ),
                            );
                        }
                        Err(fallback_error) => {
                            set_runtime_status(settings, state_text(state, UiText::WorkerError));
                            set_indicator_status(
                                settings,
                                &state_message(
                                    state,
                                    UiText::BackendVerificationFailed,
                                    &[("error", &format!("{error}; {fallback_error}"))],
                                ),
                            );
                        }
                    }
                    return;
                }
            };
            {
                let mut state = state.borrow_mut();
                state.speech_backend_active = Some(active);
                if let Some(model) = state
                    .models
                    .iter_mut()
                    .find(|model| model.catalog_id == catalog_id)
                {
                    model.installed = true;
                }
                state.speech_ready = true;
                state.speech_install_failure = None;
                state.speech_reload_on_next_use = false;
                state.speech_unloading = false;
            }
            sync_models(settings, state);
            sync_action_settings(settings, state);
            set_runtime_status(settings, state_text(state, UiText::ReadyTitle));
            let shortcut = format_hotkey(state.borrow().hotkeys.dictate.spec);
            set_indicator_status(
                settings,
                &state_message(state, UiText::ReadyHoldShortcut, &[("shortcut", &shortcut)]),
            );
            rust_app_core::diagnostics::log_line(&format!(
                "speech_backend preference={} selected={} verification=passed model={} load_ms={} warmup_ms={}",
                workers.speech_backend_preference().label(),
                active.name(),
                catalog_id,
                load_duration_ms,
                warmup_duration_ms
            ));
        }
        SpeechWorkerEvent::ModelSelected { catalog_id } => {
            if state.borrow().selected_model_id != catalog_id {
                return;
            }
            finish_download(state, &catalog_id);
            {
                let mut state = state.borrow_mut();
                for model in &mut state.models {
                    model.selected = model.catalog_id == catalog_id;
                }
            }
            let _ = save_settings(&state.borrow());
            sync_models(settings, state);
            if state.borrow().speech_ready {
                set_indicator_status(settings, state_text(state, UiText::SpeechModelSelected));
            }
        }
        SpeechWorkerEvent::Listening { session_id } => {
            state
                .borrow_mut()
                .acknowledge_speech_capture_reply(session_id, SpeechCaptureReply::Listening);
        }
        SpeechWorkerEvent::AudioLevel {
            session_id,
            peak,
            spectrum,
        } => {
            // Normally coalesced before dispatch; handled here as well so the
            // event stays meaningful if it ever arrives directly.
            apply_audio_level(session_id, peak, spectrum, state, indicator_animation);
        }
        event @ (SpeechWorkerEvent::RecordingLimitReached { session_id }
        | SpeechWorkerEvent::RecordingInterrupted { session_id }) => {
            let current = {
                let mut state = state.borrow_mut();
                let current = state.indicator_session == Some(session_id)
                    && state.registry.end(session_id).is_ok();
                if current {
                    state
                        .release_started
                        .entry(session_id)
                        .or_insert_with(Instant::now);
                }
                current
            };
            if current {
                let notice = match event {
                    SpeechWorkerEvent::RecordingLimitReached { .. } => {
                        UiText::RecordingLimitReached
                    }
                    _ => UiText::RecordingInterrupted,
                };
                set_indicator_status(settings, state_text(state, notice));
            }
        }
        // Answered before dispatch, where the notice window is at hand.
        SpeechWorkerEvent::MicrophoneSignal { .. } => {}
        SpeechWorkerEvent::Processing { session_id } => {
            state
                .borrow_mut()
                .acknowledge_speech_capture_reply(session_id, SpeechCaptureReply::Processing);
            if state.borrow().indicator_session != Some(session_id) {
                return;
            }
            if state.borrow().active_visualizer_style != Some(VisualizerStyle::Off) {
                indicator_animation.borrow_mut().begin_processing();
            }
            if let Some(active_style) = state.borrow().active_visualizer_style
                && let Some(overlay) = recording_overlays.for_style(active_style)
            {
                overlay.indicator.set_processing(true);
            }
        }
        event @ (SpeechWorkerEvent::LocalInferenceQueued { session_id }
        | SpeechWorkerEvent::LocalInferenceStarted { session_id }
        | SpeechWorkerEvent::LocalInferenceAdvanced { session_id, .. }
        | SpeechWorkerEvent::LocalInferenceFinished { session_id }) => {
            let mut state = state.borrow_mut();
            let processing = state.registry.phase(session_id) == Some(SessionPhase::Processing);
            state
                .speech_processing_watchdog
                .observe(&event, processing, Instant::now());
        }
        SpeechWorkerEvent::Completed {
            transcript,
            created_unix_ms,
        } => {
            let session_id = transcript.session_id;
            let stored = {
                let mut state = state.borrow_mut();
                state
                    .speech_processing_watchdog
                    .forget(session_id, Instant::now());
                matches!(
                    state.registry.complete(session_id, transcript.clone()),
                    Ok(rust_app_core::CompletionDisposition::Stored)
                )
            };
            let plan = {
                let mut state = state.borrow_mut();
                let (replaced_existing, awaiting_target, captured_target) = if stored {
                    state.latest_history_session = Some(session_id);
                    state.transcripts.insert(session_id, transcript.clone());
                    let before = state.history.len();
                    state
                        .history
                        .retain(|entry| entry.transcript.session_id != session_id);
                    let replaced_existing = state.history.len() != before;
                    state.history.insert(
                        0,
                        HistoryEntry {
                            transcript: transcript.clone(),
                            created_unix_ms,
                        },
                    );
                    state.history.truncate(HISTORY_RETAINED_ROWS);
                    let awaiting_target = state
                        .pending_insert_last
                        .take_if(|pending| pending.session_id == Some(session_id))
                        .map(|pending| pending.target);
                    let captured_target = state.targets.get(&session_id).copied();
                    (replaced_existing, awaiting_target, captured_target)
                } else {
                    (false, None, None)
                };
                plan_completion(stored, replaced_existing, awaiting_target, captured_target)
            };
            // Recognition is finished here. Clipboard delivery can still wait
            // for up to 2.5 seconds for a read acknowledgement; that wait is
            // not recording or speech processing and must not keep the visual
            // on screen. Keep indicator_session until insertion settles so a
            // second dictation cannot overtake the pending delivery.
            let owns_visual = stored && state.borrow().indicator_session == Some(session_id);
            if owns_visual {
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("transcription_completed");
            }
            // The insertion command leaves before any list model work.
            // docs/LATENCY_ARCHITECTURE.md keeps history persistence and
            // presentation off the release-to-insertion path.
            if let CompletionDelivery::Insert {
                target,
                add_trailing_space,
            } = plan.delivery
            {
                rust_app_core::diagnostics::log_line(&format!(
                    "transcription result=completed session={session_id} chars={} \
delivery={} target_pid={}",
                    transcript.text.chars().count(),
                    if add_trailing_space {
                        "original_target"
                    } else {
                        "insert_last_waiter"
                    },
                    target.process_id,
                ));
                let _ = workers.input.send(&InputHostCommand::InsertTranscript {
                    transcript,
                    target,
                    add_trailing_space,
                });
            } else {
                rust_app_core::diagnostics::log_line(&format!(
                    "transcription result={} session={session_id} chars={} delivery=history_only",
                    if stored {
                        "completed"
                    } else {
                        "duplicate_ignored"
                    },
                    transcript.text.chars().count(),
                ));
                // An older dictation may end while the next one is recorded.
                if state.borrow().indicator_session == Some(session_id) {
                    state.borrow_mut().indicator_session = None;
                    state.borrow_mut().active_visualizer_style = None;
                    indicator_animation.borrow_mut().stop();
                    recording_overlays.retire_all("target_lost");
                }
                if stored {
                    set_indicator_status(
                        settings,
                        state_text(state, UiText::TranscriptSavedTargetLost),
                    );
                }
            }
            match plan.history {
                HistoryUpdate::Rebuild => sync_history(settings, state),
                HistoryUpdate::PrependLatest => {
                    let state = state.borrow();
                    if let Some(entry) = state.history.first() {
                        prepend_history_row(
                            settings,
                            entry,
                            HISTORY_RETAINED_ROWS,
                            state.ui_locale,
                        );
                    }
                }
                HistoryUpdate::Unchanged => {}
            }
        }
        SpeechWorkerEvent::CredentialSaved {
            operation_id,
            provider_id,
            error,
        } => {
            providers_view::settle_credential(
                settings,
                state,
                workers,
                operation_id,
                &provider_id,
                &error,
            );
        }
        SpeechWorkerEvent::TranscriptionProviders { statuses } => {
            rust_app_core::diagnostics::log_line(&format!(
                "transcription_providers count={} available={}",
                statuses.len(),
                statuses.iter().filter(|status| status.available).count()
            ));
            {
                let mut state = state.borrow_mut();
                if state.transcription_chain.is_empty() {
                    // Never arranged: adopt the worker's own order so the list
                    // has something to show and the first change persists.
                    state.transcription_chain = statuses
                        .iter()
                        .map(|status| TranscriptionProviderEntry {
                            id: status.id.clone(),
                            enabled: status.enabled,
                            endpoint: None,
                            model: None,
                            account: None,
                        })
                        .collect();
                }
                state.transcription_providers = statuses;
            }
            sync_providers(settings, state);
            sync_action_settings(settings, state);
        }
        SpeechWorkerEvent::TranscribedRemotely {
            session_id,
            provider_id,
        } => {
            // Where the words came from is worth stating plainly: the audio
            // left the machine for this one.
            rust_app_core::diagnostics::log_line(&format!(
                "transcription session={session_id} provider={provider_id}"
            ));
            let provider = providers_view::row_display_name_localized(
                providers_view::Kind::Speech,
                &provider_id,
                active_locale(state.borrow().ui_locale),
            );
            set_indicator_status(
                settings,
                &state_message(state, UiText::TranscribedBy, &[("provider", &provider)]),
            );
        }
        SpeechWorkerEvent::Cancelled { session_id } => {
            rust_app_core::diagnostics::log_line(&format!(
                "transcription result=cancelled session={session_id}"
            ));
            let (owns_indicator, insert_was_waiting) = {
                let mut state = state.borrow_mut();
                let _ = state.registry.cancel(session_id);
                state
                    .speech_processing_watchdog
                    .forget(session_id, Instant::now());
                let insert_was_waiting = state
                    .pending_insert_last
                    .take_if(|pending| pending.session_id == Some(session_id))
                    .is_some();
                if state.indicator_session == Some(session_id) {
                    state.indicator_session = None;
                    (true, insert_was_waiting)
                } else {
                    (false, insert_was_waiting)
                }
            };
            if owns_indicator {
                state.borrow_mut().active_visualizer_style = None;
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("transcription_cancelled");
            }
            if insert_was_waiting {
                set_indicator_status(
                    settings,
                    state_text(state, UiText::LatestDictationCancelled),
                );
            }
        }
        SpeechWorkerEvent::HistoryCleared { error } => {
            record_history_clear_answer(settings, state, HistoryOwner::Speech, error);
        }
        SpeechWorkerEvent::History { entries } => {
            {
                let mut state = state.borrow_mut();
                state.history = entries;
                state.history_loaded = true;
                let historical = state.history.clone();
                for entry in historical {
                    state
                        .transcripts
                        .insert(entry.transcript.session_id, entry.transcript.clone());
                }
                state.latest_history_session = state
                    .history
                    .first()
                    .map(|entry| entry.transcript.session_id);
            }
            sync_history(settings, state);
            let pending_insert = {
                let mut state = state.borrow_mut();
                let pending = state
                    .pending_insert_last
                    .take_if(|pending| pending.session_id.is_none());
                pending.map(|pending| (state.latest_transcript().cloned(), pending.target))
            };
            match pending_insert {
                Some((Some(transcript), target)) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "insert_last decision=history_resolved session={} target_pid={}",
                        transcript.session_id, target.process_id
                    ));
                    let _ = workers.input.send(&InputHostCommand::InsertTranscript {
                        transcript,
                        target,
                        add_trailing_space: false,
                    });
                }
                Some((None, _)) => {
                    rust_app_core::diagnostics::log_line("insert_last decision=history_empty");
                    set_indicator_status(settings, state_text(state, UiText::NoTranscriptToInsert));
                }
                None => {}
            }
        }
        SpeechWorkerEvent::Failed {
            session_id,
            code,
            message,
            retryable,
            attempts,
        } => {
            if session_id.is_none() && code == "model_busy" && state.borrow().speech_unloading {
                let mut state = state.borrow_mut();
                state.speech_unloading = false;
                state.speech_reload_on_next_use = false;
                state.speech_ready = state.speech_loaded_model_id.is_some();
            }
            if matches!(
                code.as_str(),
                "model_remove" | "model_busy" | "model_in_use"
            ) {
                state.borrow_mut().removing_models.clear();
                sync_models(settings, state);
            }
            if session_id.is_none() && code == "model_prepare" {
                rust_app_core::diagnostics::log_line(&format!(
                    "speech_backend selected={} verification=failed code={code} message={message}",
                    workers.active_speech_backend().name()
                ));
                match fallback_and_initialize_speech(
                    settings,
                    recording_overlays,
                    indicator_animation,
                    state,
                    workers,
                    "model_prepare_failed",
                ) {
                    Ok(fallback) => {
                        set_runtime_status(settings, state_text(state, UiText::CheckingFallback));
                        set_indicator_status(
                            settings,
                            &state_message(
                                state,
                                UiText::BackendFailureFallback,
                                &[("code", &code), ("backend", fallback.display_name())],
                            ),
                        );
                    }
                    Err(error) => {
                        state.borrow_mut().speech_backend_active = None;
                        sync_action_settings(settings, state);
                        set_runtime_status(settings, state_text(state, UiText::WorkerError));
                        set_indicator_status(
                            settings,
                            &state_message(
                                state,
                                UiText::NoCompatibleBackend,
                                &[("error", &error.to_string())],
                            ),
                        );
                    }
                }
                return;
            }
            if session_id.is_none() && code == "model_load" {
                show_speech_model_load_failure(message, settings, state);
                return;
            }
            rust_app_core::diagnostics::log_line(&format!(
                "transcription result=failed session={session_id:?} code={code} \
retryable={retryable} message={message}"
            ));
            let (owns_indicator, insert_was_waiting) =
                session_id.map_or((false, false), |session_id| {
                    let mut state = state.borrow_mut();
                    let _ = state.registry.fail(session_id);
                    state
                        .speech_processing_watchdog
                        .forget(session_id, Instant::now());
                    let insert_was_waiting = state
                        .pending_insert_last
                        .take_if(|pending| pending.session_id == Some(session_id))
                        .is_some();
                    let owns_indicator = if state.indicator_session == Some(session_id) {
                        state.indicator_session = None;
                        true
                    } else {
                        false
                    };
                    (owns_indicator, insert_was_waiting)
                });
            if let Some(session_id) = session_id {
                let mut state = state.borrow_mut();
                state.targets.remove(&session_id);
                state.release_started.remove(&session_id);
            }
            if owns_indicator {
                state.borrow_mut().active_visualizer_style = None;
                indicator_animation.borrow_mut().stop();
                recording_overlays.retire_all("transcription_failed");
            }
            if session_id.is_some() && code == "no_speech" {
                set_indicator_status(settings, state_text(state, UiText::NoSpeechHeard));
            } else if session_id.is_some() {
                // The log keeps the technical text. Here it only hid what to do.
                let failure =
                    dictation_notice::failure(&code).unwrap_or((UiText::DictationFailed, None));
                let locale = active_locale(state.borrow().ui_locale);
                let (reason, _) = failure_in_words(locale, failure, &attempts);
                set_status_problem(settings, &reason);
            } else if insert_was_waiting {
                set_indicator_status(
                    settings,
                    state_text(state, UiText::DictationInsertionFailed),
                );
            } else {
                set_status_problem(
                    settings,
                    &state_message(
                        state,
                        UiText::TechnicalFailure,
                        &[("code", &code), ("message", &message)],
                    ),
                );
            }
        }
    }
}

#[cfg(feature = "screen-translation")]
fn finish_screen_translation_failure(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    request_id: RequestId,
    unavailable_provider: Option<ScreenUnavailableProvider>,
) -> Option<(PhysicalRect, String)> {
    // Complete the request under one borrow, returning owned presentation data
    // so no coordinator guard survives into the UI callbacks.
    let mut coordinator = coordinator.borrow_mut();
    if unavailable_provider.is_some() && !coordinator.is_active_work_request(request_id) {
        return None;
    }
    let anchor = coordinator.anchor(request_id)?;
    let source_text = coordinator.source_text(request_id)?;
    coordinator.complete(request_id);
    if let Some(provider) = unavailable_provider {
        coordinator.mark_provider_unavailable(request_id, provider);
    }
    Some((anchor, source_text))
}

#[cfg(feature = "screen-translation")]
fn finish_cancelled_screen_translation(
    coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
    request_id: RequestId,
) -> Option<PhysicalRect> {
    let mut coordinator = coordinator.borrow_mut();
    // Explicit dismiss and screen replacement have already cleared this request.
    if !coordinator.is_active_work_request(request_id) {
        return None;
    }
    coordinator.complete(request_id)
}

fn handle_translation_event(event: TranslationWorkerEvent, runtime: &RuntimeUi) {
    #[cfg(all(windows, feature = "inspect", feature = "screen-translation"))]
    let event = {
        let mut event = event;
        if let Some(probe) = runtime.screen_replay.as_ref()
            && probe.borrow_mut().intercept_manual_retry_event(&mut event)
        {
            return;
        }
        event
    };
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    if runtime
        .screen_replay
        .as_ref()
        .is_some_and(|probe| probe.borrow_mut().defer_presentation_event(&event))
    {
        return;
    }
    #[cfg(all(feature = "inspect", feature = "screen-translation"))]
    if let Some(probe) = runtime.screen_replay.as_ref()
        && let Some(resume) = probe.borrow_mut().partial_resume.as_mut()
        && resume.should_defer(&event)
    {
        resume.deferred.push(event);
        return;
    }
    let settings = &runtime.settings;
    let translation_previews = &runtime.translation_previews;
    let translator = &runtime.translator;
    let state = &runtime.state;
    let workers = &runtime.workers;
    let screen_translation = &runtime.screen_translation;
    match event {
        TranslationWorkerEvent::Ready {
            protocol_version,
            selected_catalog_id,
            selected_tier,
            models,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                state.borrow_mut().translation_worker_ready = false;
                set_indicator_status(
                    settings,
                    state_text(state, UiText::TranslationProtocolMismatch),
                );
                return;
            }
            let installed_models = models.iter().filter(|model| model.installed).count();
            rust_app_core::diagnostics::log_line(&format!(
                "translation_worker state=ready selected_catalog_id={selected_catalog_id:?} selected_tier={selected_tier:?} installed_models={installed_models}"
            ));
            let recovered_selection = {
                let mut state = state.borrow_mut();
                let previous = (
                    state.selected_translation_model_id.clone(),
                    state.selected_translation_tier,
                );
                state.translation_worker_ready = true;
                state.translation_models = models;
                state.selected_translation_model_id = selected_catalog_id.clone();
                state.selected_translation_tier = selected_tier;
                state.translation_ready = false;
                if state.translation_prepare_deferred && selected_catalog_id.is_none() {
                    state.translation_prepare_deferred = false;
                    state.translation_reload_on_next_use = false;
                }
                previous != (selected_catalog_id.clone(), selected_tier)
                    && selected_catalog_id.is_some()
            };
            if recovered_selection {
                let _ = save_settings(&state.borrow());
                rust_app_core::diagnostics::log_line(&format!(
                    "translation_model selection=recovered catalog_id={selected_catalog_id:?} tier={selected_tier:?}"
                ));
            }
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
            if selected_tier.is_none() {
                if state.borrow().local_translation_enabled() {
                    set_translation_status(
                        translator,
                        state_text(state, UiText::NoTranslationModelInstalled),
                    );
                } else {
                    set_translation_status(
                        translator,
                        state_text(state, UiText::CloudTranslationStarting),
                    );
                }
            }
            let _ = workers
                .translation
                .send(&TranslationWorkerCommand::GetHistory { limit: 20 });
        }
        TranslationWorkerEvent::ModelDownloadProgress {
            catalog_id,
            downloaded_bytes,
            total_bytes,
            preparation_id,
        } => {
            let percent = downloaded_bytes
                .saturating_mul(100)
                .checked_div(total_bytes)
                .unwrap_or(0);
            {
                let mut app = state.borrow_mut();
                if let Some(operation_id) = preparation_id {
                    app.translation_preparation_download = Some((operation_id, catalog_id.clone()));
                }
                app.downloads.insert(
                    catalog_id.clone(),
                    settings_projection::Download {
                        downloaded_bytes,
                        total_bytes,
                    },
                );
            }
            sync_translation_models(settings, state);
            let percent_text = percent.to_string();
            set_indicator_status(
                settings,
                &state_message(
                    state,
                    UiText::DownloadingNamedModel,
                    &[("model", &catalog_id), ("percent", &percent_text)],
                ),
            );
            set_translation_status(
                translator,
                &state_message(
                    state,
                    UiText::DownloadingModel,
                    &[("percent", &percent_text)],
                ),
            );
        }
        TranslationWorkerEvent::ModelPreparationStarted { .. } => {}
        TranslationWorkerEvent::ModelPreparationFinished { operation_id } => {
            let finished_download = state
                .borrow_mut()
                .translation_preparation_download
                .take_if(|(download_id, _)| *download_id == operation_id);
            if let Some((_, catalog_id)) = finished_download
                && finish_download(state, &catalog_id)
            {
                sync_translation_models(settings, state);
            }
            if !workers.translation_preparation_in_progress() {
                state
                    .borrow_mut()
                    .rearm_deferred_translation_if_no_waiters();
            }
        }
        TranslationWorkerEvent::ModelInstalled {
            catalog_id, tier, ..
        } => {
            finish_download(state, &catalog_id);
            {
                let mut state = state.borrow_mut();
                state.selected_translation_model_id = Some(catalog_id.clone());
                state.selected_translation_tier = Some(tier);
                for model in &mut state.translation_models {
                    if model.catalog_id == catalog_id {
                        model.installed = true;
                    }
                    model.selected = model.catalog_id == catalog_id;
                }
            }
            let _ = save_settings(&state.borrow());
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
        }
        TranslationWorkerEvent::LocalModelState {
            catalog_id,
            loaded,
            idle_release,
            compact_pivot_loaded,
        } => {
            apply_translation_residency(
                &mut state.borrow_mut(),
                catalog_id,
                loaded,
                idle_release,
                compact_pivot_loaded,
            );
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
        }
        // `RewriteController` takes this event before it comes here.
        TranslationWorkerEvent::Rewritten { .. } => {}
        TranslationWorkerEvent::ModelRemoved {
            catalog_id,
            removed_bytes,
            models,
            ..
        } => {
            {
                let mut app = state.borrow_mut();
                app.removing_models.remove(&catalog_id);
                app.translation_models = models;
                if app.translation_loaded_model_id.as_deref() == Some(catalog_id.as_str()) {
                    app.translation_loaded_model_id = None;
                    app.translation_ready = false;
                    app.translation_reload_on_next_use = false;
                    app.translation_unloading = false;
                }
            }
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
            let size = settings_projection::human_size(removed_bytes);
            set_indicator_status(
                settings,
                &state_message(state, UiText::ModelFilesRemoved, &[("size", &size)]),
            );
        }
        TranslationWorkerEvent::ModelReady {
            catalog_id,
            tier,
            load_duration_ms,
        } => {
            // This is the one that was missing. A model already on disk is
            // reported to 100% and then handed over as ready, never installed,
            // so its row stayed at "100 %" with a Cancel button for the rest of
            // the session and Overview announced a download that was over.
            finish_download(state, &catalog_id);
            if !state.borrow().local_translation_enabled() {
                {
                    let mut state = state.borrow_mut();
                    state.translation_ready = false;
                    for model in &mut state.translation_models {
                        model.selected = model.catalog_id == catalog_id;
                        if model.catalog_id == catalog_id {
                            model.installed = true;
                        }
                    }
                }
                sync_translation_models(settings, state);
                sync_action_settings(settings, state);
                set_translation_status(
                    translator,
                    state_text(state, UiText::CloudTranslationReady),
                );
                rust_app_core::diagnostics::log_line(&format!(
                    "translation_model state=stale_ready_ignored catalog_id={catalog_id}"
                ));
                return;
            }
            rust_app_core::diagnostics::log_line(&format!(
                "translation_model state=ready catalog_id={catalog_id} tier={tier:?} load_ms={load_duration_ms}"
            ));
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some(probe) = runtime.screen_replay.as_ref() {
                probe.borrow_mut().loaded_model_id = Some(catalog_id.clone());
            }
            {
                let mut state = state.borrow_mut();
                state.selected_translation_model_id = Some(catalog_id.clone());
                state.selected_translation_tier = Some(tier);
                state.translation_ready = true;
                state.translation_reload_on_next_use = false;
                state.translation_prepare_deferred = false;
                state.translation_unloading = false;
                for model in &mut state.translation_models {
                    model.selected = model.catalog_id == catalog_id;
                    if model.catalog_id == catalog_id {
                        model.installed = true;
                    }
                }
            }
            let _ = save_settings(&state.borrow());
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
            set_indicator_status(
                settings,
                &state_message(
                    state,
                    UiText::TranslationModelReady,
                    &[("milliseconds", &load_duration_ms.to_string())],
                ),
            );
            set_translation_status(
                translator,
                state_text(state, UiText::ReadyDirectionDetected),
            );
            // Readiness can arrive after the deadline and before the next watchdog tick.
            fail_waiting_for_translation_model(runtime, ModelWaitFailure::Timeout(Instant::now()));
            let queued_selection_translation =
                state.borrow_mut().queued_selection_translation.take();
            let queued_model_translation = state
                .borrow_mut()
                .queued_model_translation
                .take_if(|queued| queued.catalog_id == catalog_id);
            #[cfg(feature = "screen-translation")]
            let queued_screen_translation = state
                .borrow_mut()
                .queued_screen_translation
                .take()
                .filter(|wait| {
                    screen_translation
                        .borrow()
                        .is_active_work_request(wait.request.request_id)
                });
            if let Some(wait) = queued_selection_translation {
                begin_selection_translation(
                    wait.request,
                    settings,
                    translation_previews,
                    state,
                    workers,
                );
            }
            if let Some(mut queued) = queued_model_translation {
                queued.pending.started = Instant::now();
                let command = pending_translation_command(queued.request_id, &queued.pending);
                let origin = queued.pending.origin;
                state
                    .borrow_mut()
                    .pending_translations
                    .insert(queued.request_id, queued.pending);
                if let Err(error) = workers.translation.send(&command) {
                    let failed = state
                        .borrow_mut()
                        .pending_translations
                        .remove(&queued.request_id);
                    state
                        .borrow_mut()
                        .selection_release_gates
                        .remove(&queued.request_id);
                    let message = state_message(
                        state,
                        UiText::CouldNotStartTranslation,
                        &[("error", &error.to_string())],
                    );
                    match failed
                        .as_ref()
                        .map(|pending| pending.origin)
                        .unwrap_or(origin)
                    {
                        TranslationOrigin::Translator => {
                            if let Some(translator) = translator.upgrade() {
                                translator.set_processing(false);
                                translator.set_presentation_state(4);
                                translator.set_notice_headline(message.clone().into());
                                translator.set_notice_detail("".into());
                                translator.set_status_text(message.clone().into());
                            }
                        }
                        TranslationOrigin::Selection { target, .. } => {
                            show_selection_translation_preview(
                                queued.request_id,
                                target,
                                failed
                                    .as_ref()
                                    .map_or("", |pending| pending.source_text.as_str()),
                                &message,
                                translation_previews,
                                true,
                            );
                        }
                        TranslationOrigin::ScreenRegion { anchor } => {
                            screen_translation.borrow_mut().complete(queued.request_id);
                            show_screen_translation_preview(
                                queued.request_id,
                                anchor,
                                failed
                                    .as_ref()
                                    .map_or("", |pending| pending.source_text.as_str()),
                                &message,
                                translation_previews,
                                true,
                            );
                        }
                    }
                    set_status_problem(settings, &message);
                } else {
                    set_indicator_status(settings, state_text(state, UiText::TranslatingNow));
                    rust_app_core::diagnostics::log_line(&format!(
                        "translation_pipeline request={} stage=redispatched_after_pack_install catalog_id={catalog_id}",
                        queued.request_id
                    ));
                }
            }
            #[cfg(feature = "screen-translation")]
            if let Some(wait) = queued_screen_translation {
                begin_screen_translation(wait.request, runtime);
            }
        }
        TranslationWorkerEvent::ModelSelected { catalog_id, tier } => {
            {
                let mut state = state.borrow_mut();
                state.selected_translation_model_id = Some(catalog_id.clone());
                state.selected_translation_tier = Some(tier);
                for model in &mut state.translation_models {
                    model.selected = model.catalog_id == catalog_id;
                }
            }
            let _ = save_settings(&state.borrow());
            sync_translation_models(settings, state);
            sync_action_settings(settings, state);
        }
        TranslationWorkerEvent::Partial {
            request_id,
            translated_text,
            first_token_duration_ms,
            tokenize_duration_ms,
            chunk_index,
            chunk_count,
        } => {
            let pending = {
                let mut state = state.borrow_mut();
                state
                    .pending_translations
                    .get_mut(&request_id)
                    .map(|pending| {
                        let first_partial = !pending.first_partial_shown;
                        pending.first_partial_shown = true;
                        (
                            pending.origin,
                            pending.started.elapsed().as_millis() as u64,
                            pending.request_started_unix_ms,
                            first_partial,
                            pending.source_text.clone(),
                            pending
                                .stable_paragraphs
                                .as_mut()
                                .and_then(|stream| stream.observe(&translated_text, chunk_index)),
                        )
                    })
            };
            let Some((
                origin,
                translation_elapsed_ms,
                request_started_unix_ms,
                first_partial,
                source_text,
                stable_screen_text,
            )) = pending
            else {
                return;
            };

            match origin {
                TranslationOrigin::Translator => {
                    if let Some(translator) = translator.upgrade() {
                        settings_view::invalidate_translator_copy(&translator, state);
                        translator.set_result_text(translated_text.into());
                        let status = if chunk_count > 1 {
                            state_message(
                                state,
                                UiText::TranslatingLocallyProgress,
                                &[
                                    ("chunk", &chunk_index.to_string()),
                                    ("total", &chunk_count.to_string()),
                                ],
                            )
                        } else {
                            state_text(state, UiText::TranslatingLocally).to_owned()
                        };
                        translator.set_status_text(status.into());
                        translator.set_processing(true);
                        translator.set_presentation_state(1);
                    }
                }
                TranslationOrigin::Selection {
                    target,
                    delivery: TranslationDelivery::Preview,
                } => {
                    show_selection_translation_preview(
                        request_id,
                        target,
                        &source_text,
                        &translated_text,
                        translation_previews,
                        false,
                    );
                }
                TranslationOrigin::Selection { .. } => {}
                TranslationOrigin::ScreenRegion { anchor } => {
                    if let Some(stable_text) = stable_screen_text {
                        show_screen_translation_preview(
                            request_id,
                            anchor,
                            &source_text,
                            &stable_text,
                            translation_previews,
                            false,
                        );
                    }
                }
            }

            if first_partial {
                rust_app_core::diagnostics::log_line(&format!(
                    "translation_pipeline request={} stage=first_partial \
                     model_first_token_ms={} tokenize_ms={} chunk={}/{} \
                     translation_elapsed_ms={} end_to_end_ms={}",
                    request_id,
                    first_token_duration_ms,
                    tokenize_duration_ms,
                    chunk_index,
                    chunk_count,
                    translation_elapsed_ms,
                    unix_ms().saturating_sub(request_started_unix_ms),
                ));
            }
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::ScreenBlockPartial {
            request_id,
            base_revision,
            block_id,
            translated_text,
            direction,
        } => {
            let accepted = {
                let mut coordinator = screen_translation.borrow_mut();
                if !coordinator.is_active_work_request(request_id) {
                    return;
                }
                coordinator.apply_partial(
                    request_id,
                    base_revision,
                    block_id,
                    translated_text,
                    direction,
                )
            };
            match accepted {
                Ok(_) => {
                    screen_translation
                        .borrow_mut()
                        .note_translation_progress(request_id);
                    schedule_screen_snapshot_checkpoint(request_id, runtime);
                    let has_result = runtime
                        .screen_result_windows
                        .borrow()
                        .slot_for_request(request_id)
                        .is_some();
                    if !has_result {
                        // Create the first result before a terminal error can arrive.
                        refresh_screen_partial(request_id, runtime);
                    } else if screen_translation
                        .borrow_mut()
                        .queue_partial_refresh(request_id)
                    {
                        // Layout and pixel repair cover the whole image. Coalesce
                        // later rows while accepting them immediately in the document.
                        Timer::single_shot(std::time::Duration::from_millis(100), move || {
                            dispatch_runtime_event(RuntimeEvent::ScreenPartialRefresh(request_id));
                        });
                    }
                }
                Err(error) => rust_app_core::diagnostics::log_line(&format!(
                    "screen_translation request={request_id} stage=block_partial result=stale_or_invalid error={error:?}"
                )),
            }
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::ScreenBlocksCompleted {
            request_id,
            base_revision,
            blocks,
            source_language,
            target_language,
            source_uncertain,
            capabilities,
            processing_duration_ms,
        } => {
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some(probe) = runtime.screen_replay.as_ref() {
                probe.borrow_mut().observe_raw_screen_completion(request_id);
            }
            let (anchor, projection) = {
                let mut coordinator = screen_translation.borrow_mut();
                if !coordinator.is_active_work_request(request_id) {
                    return;
                }
                let anchor = coordinator.anchor(request_id);
                let projection = coordinator.apply_completed(
                    request_id,
                    base_revision,
                    blocks,
                    source_language,
                    target_language,
                    capabilities,
                );
                if projection.is_ok() {
                    coordinator.set_source_uncertain(request_id, source_uncertain);
                }
                (anchor, projection)
            };
            match (anchor, projection) {
                (Some(anchor), Ok(projection)) => {
                    let snapshot_result =
                        completed_screen_result_snapshot(screen_translation, request_id);
                    match snapshot_result {
                        Ok((snapshot, _, _)) => {
                            show_screen_image_result(request_id, anchor, &snapshot, false, runtime);
                            if runtime.dense_captures.borrow().contains(&request_id) {
                                let slot = runtime
                                    .screen_result_windows
                                    .borrow()
                                    .slot_for_request(request_id);
                                if let Some(slot) = slot {
                                    set_screen_action_notice(
                                        &slot.window,
                                        &state_message(
                                            state,
                                            UiText::ScreenTooDense,
                                            &[("count", &snapshot.blocks.len().to_string())],
                                        ),
                                    );
                                }
                            }
                            persist_completed_screen_snapshot(
                                &snapshot,
                                Some(rust_protocol::ScreenTranslationDirection {
                                    source_language,
                                    target_language,
                                }),
                                runtime,
                            );
                            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
                            if let Some(probe) = runtime.screen_replay.as_ref() {
                                let mut probe = probe.borrow_mut();
                                if probe.request_id == Some(request_id) {
                                    probe.completed = true;
                                    probe.record(format!(
                                        "request={request_id} real_translation_blocks={} completed_blocks={} failed_blocks={}",
                                        snapshot.blocks.len(),
                                        snapshot.blocks.iter().filter(|block| block.completion == rust_protocol::BlockCompletion::Completed).count(),
                                        snapshot.blocks.iter().filter(|block| block.completion != rust_protocol::BlockCompletion::Completed).count()
                                    ));
                                }
                            }
                        }
                        Err(error) => {
                            show_screen_translation_preview(
                                request_id,
                                anchor,
                                &projection.source_text,
                                &projection.translated_text,
                                translation_previews,
                                true,
                            );
                            rust_app_core::diagnostics::log_line(&format!(
                                "screen_translation request={request_id} stage=result_snapshot result=failed error={error:?}"
                            ));
                        }
                    }
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_translation request={request_id} stage=translated revision={} structured={} context={} glossary={} duration_ms={processing_duration_ms}",
                        projection.revision,
                        projection.capabilities.structured_blocks,
                        projection.capabilities.context_instructions,
                        projection.capabilities.glossary_guidance,
                    ));
                }
                (anchor, Err(error)) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_translation request={request_id} stage=translated result=stale_or_invalid error={error:?}"
                    ));
                    if let Some(anchor) = anchor
                        && !matches!(
                            error,
                            DocumentError::RequestMismatch
                                | DocumentError::RevisionMismatch
                                | DocumentError::MachineResultAlreadyApplied
                        )
                    {
                        screen_translation.borrow_mut().complete(request_id);
                        show_screen_translation_error(
                            request_id,
                            anchor,
                            state_text(state, UiText::TranslationFailedTryAgain),
                            runtime,
                        );
                    }
                }
                (None, Ok(_)) => {}
            }
        }
        #[cfg(not(feature = "screen-translation"))]
        event @ (TranslationWorkerEvent::ScreenBlockPartial { .. }
        | TranslationWorkerEvent::ScreenBlocksCompleted { .. }) => {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_worker event={} stage=screen_feature_disabled",
                rust_protocol::translation_event_name(&event)
            ));
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::GlossaryList {
            operation_id,
            entries,
        } => {
            if runtime
                .glossary_view
                .borrow_mut()
                .apply_list(operation_id, entries)
            {
                sync_glossary_settings(runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::GlossarySaved {
            operation_id,
            entry,
        } => {
            let editor_saved = runtime
                .active_screen_editor
                .borrow_mut()
                .as_mut()
                .is_some_and(|active| active.state.finish_glossary_save(operation_id));
            if editor_saved {
                runtime.glossary_view.borrow_mut().merge_entry(entry);
            } else if !runtime
                .glossary_view
                .borrow_mut()
                .apply_saved(operation_id, entry)
            {
                return;
            }
            sync_glossary_settings(runtime);
            if editor_saved {
                let host = runtime
                    .active_screen_editor
                    .borrow()
                    .as_ref()
                    .map(|editor| editor.host_window_handle);
                if let Some(slot) = host.and_then(|handle| {
                    runtime
                        .screen_result_windows
                        .borrow()
                        .slot_by_handle(handle)
                }) {
                    slot.window.set_screen_editor_saving(false);
                    slot.window.set_screen_save_error(false);
                    slot.window.set_screen_saved(true);
                    let window = Rc::clone(&slot.window);
                    Timer::single_shot(std::time::Duration::from_secs(2), move || {
                        window.set_screen_saved(false);
                    });
                }
            }
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::GlossaryDeleted {
            operation_id,
            entry_id,
        } => {
            if runtime
                .glossary_view
                .borrow_mut()
                .apply_deleted(operation_id, &entry_id)
            {
                sync_glossary_settings(runtime);
            }
        }
        #[cfg(feature = "screen-translation")]
        TranslationWorkerEvent::GlossaryFailed {
            operation_id,
            code,
            message,
            retryable,
        } => {
            let editor_failed = runtime
                .active_screen_editor
                .borrow_mut()
                .as_mut()
                .is_some_and(|active| {
                    active
                        .state
                        .fail(operation_id, format!("{code}: {message}"), retryable)
                });
            if editor_failed {
                if let Some(active) = runtime.active_screen_editor.borrow().as_ref()
                    && let Some(slot) = runtime
                        .screen_result_windows
                        .borrow()
                        .slot_by_handle(active.host_window_handle)
                {
                    slot.window.set_screen_editor_saving(false);
                    slot.window.set_screen_save_error(true);
                }
            } else if runtime.glossary_view.borrow_mut().apply_failure(
                operation_id,
                format!("{code}: {message}"),
                retryable,
            ) {
                sync_glossary_settings(runtime);
            }
        }
        #[cfg(not(feature = "screen-translation"))]
        event @ (TranslationWorkerEvent::GlossaryList { .. }
        | TranslationWorkerEvent::GlossarySaved { .. }
        | TranslationWorkerEvent::GlossaryDeleted { .. }
        | TranslationWorkerEvent::GlossaryFailed { .. }) => {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_worker event={} stage=screen_feature_disabled",
                rust_protocol::translation_event_name(&event)
            ));
        }
        TranslationWorkerEvent::Completed {
            result,
            created_unix_ms,
        } => {
            let pending = {
                let mut state = state.borrow_mut();
                let history_enabled = state.history_enabled;
                record_translation_history(
                    &mut state.translation_history,
                    history_enabled,
                    &result,
                    created_unix_ms,
                );
                state.pending_translations.remove(&result.request_id)
            };
            route_translation_result(
                result,
                pending,
                settings,
                translation_previews,
                translator,
                state,
                workers,
                screen_translation,
            );
        }
        TranslationWorkerEvent::RequestFailed {
            request_id,
            failure,
        } => {
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some(probe) = runtime.screen_replay.as_ref() {
                let mut probe = probe.borrow_mut();
                if probe.cancelled_request_ids.contains(&request_id) {
                    probe.finish(Err(format!(
                        "cancelled request={request_id} received late RequestFailed"
                    )));
                }
                if probe.request_id == Some(request_id) {
                    probe.failure_kind = Some(failure.kind.clone());
                    let mut reason =
                        format!("kind={:?} provider={:?}", failure.kind, failure.provider_id);
                    if probe.partial_resume.is_none() {
                        let detail: String = failure.detail.chars().take(512).collect();
                        reason.push_str(&format!(" detail={detail:?}"));
                    }
                    probe.failure = Some(reason);
                    let recorded_failure = probe.failure.clone();
                    probe.record(format!(
                        "request={request_id} real_worker_failure={recorded_failure:?}"
                    ));
                    if probe.step() == Some(ReplayStep::WorkerFailure)
                        && (failure.kind != TranslationFailureKind::UnsupportedRequest
                            || !failure
                                .detail
                                .contains("source and target languages are the same"))
                    {
                        probe.finish(Err(format!("worker-failure request={request_id} did not return expected UnsupportedRequest")));
                    }
                }
            }
            // Provider detail can include echoed text. Record the typed cause
            // before cleanup so it survives a later presentation failure.
            rust_app_core::diagnostics::log_line(&format!(
                "translation_pipeline request={request_id} stage=failed kind={:?} provider={:?}",
                failure.kind,
                failure.provider_id.as_deref().unwrap_or("none"),
            ));
            let (mut pending, install_offer) = {
                let mut app = state.borrow_mut();
                let pending = app.pending_translations.remove(&request_id);
                let install_offer = pending.as_ref().and_then(|_| {
                    required_compact_install(
                        &failure,
                        &app.translation_models,
                        app.queued_model_translation.is_some(),
                    )
                });
                (pending, install_offer)
            };
            if let Some((offer, pending_translation)) =
                take_pending_translation_install_offer(install_offer, &mut pending)
            {
                let origin = pending_translation.origin;
                let source_text = pending_translation.source_text.clone();
                let size = settings_projection::human_size(offer.size_bytes);
                let offer_message = state_message(
                    state,
                    UiText::CompactModelDownloadOffer,
                    &[("model", &offer.display_name), ("size", &size)],
                );
                let offer_action = state_text(state, UiText::DownloadModel);
                state.borrow_mut().queued_model_translation = Some(QueuedModelTranslation {
                    catalog_id: offer.catalog_id.clone(),
                    request_id,
                    pending: pending_translation,
                    model_wait_deadline: None,
                });
                match origin {
                    TranslationOrigin::Translator => {
                        if let Some(translator) = translator.upgrade() {
                            translator.set_processing(false);
                            translator.set_presentation_state(3);
                            translator.set_notice_headline(offer_message.clone().into());
                            translator.set_notice_detail("".into());
                            translator.set_status_text(offer_message.clone().into());
                            translator.set_model_offer_action(offer_action.into());
                            translator.set_model_offer_visible(true);
                        }
                    }
                    TranslationOrigin::Selection {
                        target,
                        delivery: TranslationDelivery::Preview,
                    } => {
                        show_selection_translation_preview(
                            request_id,
                            target,
                            &source_text,
                            &offer_message,
                            translation_previews,
                            true,
                        );
                        if let Some(slot) =
                            translation_previews.borrow().slot_for_request(request_id)
                        {
                            slot.preview.set_pin_enabled(false);
                            slot.preview.set_model_offer_action(offer_action.into());
                            slot.preview.set_model_offer_visible(true);
                        }
                    }
                    TranslationOrigin::Selection { .. } => {}
                    TranslationOrigin::ScreenRegion { anchor } => {
                        show_screen_translation_preview(
                            request_id,
                            anchor,
                            &source_text,
                            &offer_message,
                            translation_previews,
                            true,
                        );
                        if let Some(slot) =
                            translation_previews.borrow().slot_for_request(request_id)
                        {
                            slot.preview.set_pin_enabled(false);
                            slot.preview.set_model_offer_action(offer_action.into());
                            slot.preview.set_model_offer_visible(true);
                        }
                    }
                }
                set_indicator_status(settings, &offer_message);
                rust_app_core::diagnostics::log_line(&format!(
                    "translation_pipeline request={request_id} stage=required_pack_consent catalog_id={} bytes={}",
                    offer.catalog_id, offer.size_bytes
                ));
                return;
            }
            state
                .borrow_mut()
                .selection_release_gates
                .remove(&request_id);
            let locale = active_locale(state.borrow().ui_locale);
            let notice = translator_status::failure_notice(
                locale,
                &failure,
                &state.borrow().translation_models,
            );
            let message = notice.message();

            match pending.as_ref().map(|pending| pending.origin) {
                Some(TranslationOrigin::Translator) => {
                    if let Some(translator) = translator.upgrade() {
                        translator.set_processing(false);
                        translator.set_presentation_state(4);
                        translator.set_notice_headline(notice.headline.clone().into());
                        translator.set_notice_detail(notice.detail.clone().into());
                        translator.set_status_text(message.clone().into());
                    }
                }
                Some(TranslationOrigin::Selection { target, .. }) => {
                    if translation_previews
                        .borrow()
                        .slot_for_request(request_id)
                        .is_none()
                    {
                        translation_previews
                            .borrow_mut()
                            .reserve_current(request_id);
                    }
                    show_selection_translation_preview(
                        request_id,
                        target,
                        &pending.as_ref().expect("pending translation").source_text,
                        &message,
                        translation_previews,
                        true,
                    );
                }
                Some(TranslationOrigin::ScreenRegion { anchor }) => {
                    screen_translation.borrow_mut().complete(request_id);
                    show_screen_translation_preview(
                        request_id,
                        anchor,
                        &pending.as_ref().expect("pending translation").source_text,
                        &message,
                        translation_previews,
                        true,
                    );
                }
                None => {
                    #[cfg(feature = "screen-translation")]
                    if let Some((anchor, _source_text)) = finish_screen_translation_failure(
                        screen_translation,
                        request_id,
                        ScreenUnavailableProvider::from_failure(&failure),
                    ) {
                        show_screen_translation_error(request_id, anchor, &message, runtime);
                    }
                }
            }

            match notice.severity {
                translator_status::TranslatorSeverity::Warning => {
                    set_indicator_status(settings, &message);
                }
                translator_status::TranslatorSeverity::Error => {
                    set_status_problem(settings, &message);
                }
            }
        }
        TranslationWorkerEvent::CredentialSaved {
            operation_id,
            provider_id,
            error,
        } => {
            providers_view::settle_credential(
                settings,
                state,
                workers,
                operation_id,
                &provider_id,
                &error,
            );
        }
        TranslationWorkerEvent::RewriteProviders { statuses } => {
            rewriting_view::set_statuses(settings, state, statuses);
        }
        TranslationWorkerEvent::RewriteModels {
            operation_id,
            provider_id,
            models,
            failure,
        } => {
            rewriting_view::settle_models(
                settings,
                state,
                operation_id,
                &provider_id,
                models,
                failure.as_ref(),
            );
        }
        TranslationWorkerEvent::TranslationProviders { statuses } => {
            rust_app_core::diagnostics::log_line(&format!(
                "translation_providers count={} available={}",
                statuses.len(),
                statuses.iter().filter(|status| status.available).count()
            ));
            {
                let mut state = state.borrow_mut();
                if state.translation_chain.is_empty() {
                    // Never arranged: adopt the worker's own order so the list
                    // has something to show and the first change persists.
                    state.translation_chain = statuses
                        .iter()
                        .map(|status| TranslationProviderEntry {
                            id: status.id.clone(),
                            enabled: status.enabled,
                            region: None,
                        })
                        .collect();
                }
                state.translation_providers = statuses;
            }
            sync_providers(settings, state);
        }
        TranslationWorkerEvent::Cancelled { request_id } => {
            #[cfg(all(feature = "inspect", feature = "screen-translation"))]
            if let Some(probe) = runtime.screen_replay.as_ref() {
                let mut probe = probe.borrow_mut();
                if probe.request_id == Some(request_id) {
                    probe.cancel_ack = true;
                    probe.record(format!(
                        "request={request_id} matching_worker_cancelled=true"
                    ));
                }
            }
            let pending = {
                let mut app = state.borrow_mut();
                app.selection_release_gates.remove(&request_id);
                app.pending_translations.remove(&request_id)
            };
            rust_app_core::diagnostics::log_line(&format!(
                "translation_pipeline request={} stage=cancelled",
                request_id
            ));
            #[cfg(feature = "screen-translation")]
            if pending.is_none()
                && let Some(anchor) =
                    finish_cancelled_screen_translation(screen_translation, request_id)
            {
                let owns_preview = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(request_id)
                    .is_some()
                    || translation_previews
                        .borrow()
                        .slot_for_request(request_id)
                        .is_some();
                if owns_preview {
                    let message = screen_translation_outcome_text(
                        state.borrow().ui_locale,
                        ScreenTranslationOutcome::Cancelled,
                    );
                    show_screen_translation_error(request_id, anchor, message, runtime);
                }
                return;
            }
            if matches!(
                pending.as_ref().map(|pending| pending.origin),
                Some(TranslationOrigin::ScreenRegion { .. })
            ) {
                screen_translation.borrow_mut().close(request_id);
            }
            #[cfg(feature = "screen-translation")]
            {
                let cancelled_retry = runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(request_id)
                    .is_some_and(|slot| slot.window.get_screen_translating());
                if cancelled_retry {
                    runtime
                        .screen_result_windows
                        .borrow_mut()
                        .retire(request_id, "translation_cancelled");
                }
            }
            if matches!(
                pending.as_ref().map(|pending| pending.origin),
                Some(TranslationOrigin::Translator)
            ) && let Some(translator) = translator.upgrade()
            {
                translator.set_processing(false);
                translator.set_presentation_state(0);
                translator.set_notice_headline("".into());
                translator.set_notice_detail("".into());
                translator.set_status_text(state_text(state, UiText::TranslationCancelled).into());
            }
            let request_slot = { translation_previews.borrow().slot_for_request(request_id) };
            if let Some(slot) = request_slot
                && !slot.preview.get_pinned()
            {
                let is_current = {
                    let previews = translation_previews.borrow();
                    slint_window_handle(previews.current.preview.window())
                        == slint_window_handle(slot.preview.window())
                };
                retire_runtime_translation_preview(&slot, "translation_cancelled", runtime);
                if is_current {
                    translation_previews.borrow_mut().current_request = None;
                }
            }
        }
        TranslationWorkerEvent::History { entries } => {
            let mut state = state.borrow_mut();
            state.translation_history = if state.history_enabled {
                entries
            } else {
                Vec::new()
            };
        }
        TranslationWorkerEvent::HistoryCleared { error } => {
            record_history_clear_answer(settings, state, HistoryOwner::Translation, error);
        }
        TranslationWorkerEvent::Failed {
            request_id,
            catalog_id,
            code,
            message,
            ..
        } => {
            let affects_selected_model = request_id.is_none()
                && catalog_id.as_deref().is_none_or(|failed_id| {
                    state.borrow().selected_translation_model_id.as_deref() == Some(failed_id)
                });
            if affects_selected_model
                && matches!(
                    code.as_str(),
                    "translation_worker" | "model_install_cancelled"
                )
            {
                let mut app = state.borrow_mut();
                if app.translation_prepare_deferred && app.local_translation_enabled() {
                    app.translation_reload_on_next_use = true;
                }
            }
            if matches!(
                code.as_str(),
                "model_remove" | "model_busy" | "model_in_use"
            ) {
                if let Some(catalog_id) = catalog_id.as_deref() {
                    state.borrow_mut().removing_models.remove(catalog_id);
                } else {
                    state.borrow_mut().removing_models.clear();
                }
                sync_translation_models(settings, state);
            }
            // A download that has ended stops offering a Cancel. The worker
            // names the row it belongs to, so exactly that row ends — this used
            // to guess from whatever happened to be downloading, and ended all
            // of them.
            if let Some(catalog_id) = catalog_id.as_deref() {
                finish_download(state, catalog_id);
                sync_translation_models(settings, state);
            }
            let pending = request_id.and_then(|id| {
                let mut app = state.borrow_mut();
                app.selection_release_gates.remove(&id);
                app.pending_translations.remove(&id)
            });
            let queued_model = if request_id.is_none() {
                let mut app = state.borrow_mut();
                let is_same_install = app.queued_model_translation.as_ref().is_some_and(|queued| {
                    catalog_id
                        .as_deref()
                        .is_none_or(|failed_id| failed_id == queued.catalog_id)
                });
                if is_same_install {
                    app.queued_model_translation.take()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(queued) = queued_model.as_ref() {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&queued.request_id);
            }
            let queued_selection = if affects_selected_model {
                state
                    .borrow_mut()
                    .queued_selection_translation
                    .take()
                    .map(|wait| wait.request)
            } else {
                None
            };
            if let Some(queued) = queued_selection.as_ref() {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&queued.request_id);
            }
            #[cfg(feature = "screen-translation")]
            let queued_screen = if affects_selected_model {
                state
                    .borrow_mut()
                    .queued_screen_translation
                    .take()
                    .map(|wait| wait.request)
            } else {
                None
            };
            let technical_message = state_message(
                state,
                UiText::TechnicalFailure,
                &[("code", &code), ("message", &message)],
            );
            match pending.as_ref().map(|pending| pending.origin) {
                Some(TranslationOrigin::ScreenRegion { anchor }) => {
                    let request_id = request_id.expect("pending request has an id");
                    screen_translation.borrow_mut().complete(request_id);
                    #[cfg(feature = "screen-translation")]
                    show_screen_translation_error(request_id, anchor, &technical_message, runtime);
                    #[cfg(not(feature = "screen-translation"))]
                    show_screen_translation_preview(
                        request_id,
                        anchor,
                        &pending.as_ref().expect("pending translation").source_text,
                        &technical_message,
                        translation_previews,
                        true,
                    );
                }
                _ => {
                    if let Some(request_id) = request_id {
                        #[cfg(feature = "screen-translation")]
                        if let Some((anchor, _source_text)) =
                            finish_screen_translation_failure(screen_translation, request_id, None)
                        {
                            show_screen_translation_error(
                                request_id,
                                anchor,
                                &technical_message,
                                runtime,
                            );
                        } else {
                            translation_previews
                                .borrow_mut()
                                .clear_current_request(request_id);
                        }
                        #[cfg(not(feature = "screen-translation"))]
                        translation_previews
                            .borrow_mut()
                            .clear_current_request(request_id);
                    }
                }
            }
            if let Some(queued) = queued_selection {
                show_selection_translation_preview(
                    queued.request_id,
                    queued.target,
                    &queued.text,
                    &technical_message,
                    translation_previews,
                    true,
                );
            }
            #[cfg(feature = "screen-translation")]
            if let Some(queued) = queued_screen {
                screen_translation.borrow_mut().complete(queued.request_id);
                show_screen_translation_error(
                    queued.request_id,
                    queued.anchor,
                    &technical_message,
                    runtime,
                );
            }
            if let Some(queued) = queued_model.as_ref() {
                match queued.pending.origin {
                    TranslationOrigin::Translator => {
                        if let Some(translator) = translator.upgrade() {
                            translator.set_processing(false);
                            translator.set_presentation_state(4);
                            translator.set_notice_headline(technical_message.clone().into());
                            translator.set_notice_detail("".into());
                            translator.set_status_text(technical_message.clone().into());
                        }
                    }
                    TranslationOrigin::Selection { target, .. } => {
                        show_selection_translation_preview(
                            queued.request_id,
                            target,
                            &queued.pending.source_text,
                            &technical_message,
                            translation_previews,
                            true,
                        );
                    }
                    TranslationOrigin::ScreenRegion { anchor } => {
                        screen_translation.borrow_mut().complete(queued.request_id);
                        #[cfg(feature = "screen-translation")]
                        show_screen_translation_error(
                            queued.request_id,
                            anchor,
                            &technical_message,
                            runtime,
                        );
                        #[cfg(not(feature = "screen-translation"))]
                        show_screen_translation_preview(
                            queued.request_id,
                            anchor,
                            &queued.pending.source_text,
                            &technical_message,
                            translation_previews,
                            true,
                        );
                    }
                }
            }
            if matches!(
                pending.as_ref().map(|pending| pending.origin),
                Some(TranslationOrigin::Translator)
            ) {
                set_translation_status(
                    translator,
                    &state_message(
                        state,
                        UiText::TechnicalFailure,
                        &[("code", &code), ("message", &message)],
                    ),
                );
            }
            set_indicator_status(settings, &technical_message);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn route_translation_result(
    result: TranslationResult,
    pending: Option<PendingTranslation>,
    settings: &slint::Weak<SettingsWindow>,
    translation_previews: &Rc<RefCell<TranslationPreviewRegistry>>,
    translator: &slint::Weak<TranslatorWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    screen_translation: &Rc<RefCell<ScreenTranslationCoordinator>>,
) {
    let Some(pending) = pending else {
        return;
    };
    rust_app_core::diagnostics::log_line(&format!(
        "translation_pipeline request={} stage=completed model_ms={} \
         model_first_token_ms={} tokenize_ms={} chunks={} backend_requests={} \
         translation_elapsed_ms={} end_to_end_ms={}",
        result.request_id,
        result.processing_duration_ms,
        result.first_token_duration_ms,
        result.tokenize_duration_ms,
        result.chunk_count,
        result.backend_request_count,
        pending.started.elapsed().as_millis(),
        unix_ms().saturating_sub(pending.request_started_unix_ms),
    ));
    // Where the words came from, from the result itself. It used to be
    // announced in its own event just before this one, and then overwritten
    // here by a sentence that said "locally" whatever had happened.
    let locale = active_locale(state.borrow().ui_locale);
    let fallback_notice = translator_status::completion_notice(locale, &result);
    let values_notice = translator_status::protected_values_notice(locale, &result);
    let values_warning = result
        .protected_values_changed
        .then_some(values_notice.as_str());
    if result.protected_values_changed {
        rust_app_core::diagnostics::log_line(&format!(
            "translation_pipeline request={} stage=completed protected_values_changed=true",
            result.request_id
        ));
    }
    let origin =
        settings_projection::translation_origin_localized(result.provider.as_deref(), locale);
    let completed = settings_projection::translation_completed_sentence_localized(
        result.provider.as_deref(),
        locale,
    );
    let completion_status = match pending.origin {
        TranslationOrigin::Translator => {
            if let Some(translator) = translator.upgrade() {
                state.borrow_mut().translator_direction.complete(
                    result.request_id,
                    translator.get_source_text().as_str(),
                    &pending.source_text,
                    &result.translated_text,
                    (result.source_language, result.target_language),
                );
                settings_view::invalidate_translator_copy(&translator, state);
                translator.set_result_text(result.translated_text.into());
                let status = fallback_notice.as_ref().map_or_else(
                    || {
                        format!(
                            "{} → {} · {} ms · {origin}",
                            result.source_language.code().to_uppercase(),
                            result.target_language.code().to_uppercase(),
                            result.processing_duration_ms
                        )
                    },
                    translator_status::TranslatorNotice::message,
                );
                translator.set_presentation_state(if fallback_notice.is_some() { 3 } else { 2 });
                translator.set_notice_headline(
                    fallback_notice
                        .as_ref()
                        .map(|notice| notice.headline.as_str())
                        .unwrap_or("")
                        .into(),
                );
                translator.set_notice_detail(
                    fallback_notice
                        .as_ref()
                        .map(|notice| notice.detail.as_str())
                        .unwrap_or("")
                        .into(),
                );
                translator.set_status_text(status.into());
                translator.set_processing(false);
            }
            fallback_notice
                .as_ref()
                .map_or(completed, translator_status::TranslatorNotice::message)
        }
        TranslationOrigin::Selection { target, delivery } => match delivery
            .for_selection_result(&result.translated_text, result.protected_values_changed)
        {
            TranslationDelivery::Preview => {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&result.request_id);
                show_translation_preview_at(
                    result.request_id,
                    Some(TranslationPreviewAnchor::Target(target)),
                    &result.source_text,
                    &result.translated_text,
                    values_warning,
                    translation_previews,
                    true,
                );
                completed
            }
            TranslationDelivery::Replace => {
                match dispatch_or_defer_selection_replacement(
                    state,
                    workers,
                    result.request_id,
                    target,
                    result.translated_text,
                    Some(pending.source_text),
                ) {
                    ReplacementDispatch::Dispatched => completed,
                    ReplacementDispatch::Deferred => {
                        state_text(state, UiText::TranslationWaitingRelease).to_owned()
                    }
                    ReplacementDispatch::Blocked(message) => {
                        state_message(state, UiText::TranslationReadyBut, &[("message", &message)])
                    }
                }
            }
            TranslationDelivery::Copy => {
                state
                    .borrow_mut()
                    .selection_release_gates
                    .remove(&result.request_id);
                let _ = workers.input.send(&InputHostCommand::CopyText {
                    request_id: result.request_id,
                    text: result.translated_text,
                });
                completed
            }
        },
        TranslationOrigin::ScreenRegion { anchor } => {
            screen_translation.borrow_mut().complete(result.request_id);
            show_translation_preview_at(
                result.request_id,
                Some(TranslationPreviewAnchor::ScreenRegion(anchor)),
                &result.source_text,
                &result.translated_text,
                values_warning,
                translation_previews,
                true,
            );
            completed
        }
    };
    // Keep the warning in the status even if the preview was superseded.
    let completion_status =
        if values_notice.is_empty() || completion_status.contains(&values_notice) {
            completion_status
        } else {
            format!("{completion_status} {values_notice}")
        };
    set_indicator_status(settings, &completion_status);
}

#[derive(Debug, PartialEq, Eq)]
enum ReplacementDispatch {
    Dispatched,
    Deferred,
    Blocked(String),
}

fn release_gate_after_input_release(
    gate: Option<SelectionReleaseGate>,
) -> (
    Option<SelectionReleaseGate>,
    Option<(TargetSnapshot, String)>,
) {
    match gate {
        Some(SelectionReleaseGate::AwaitingReplacement { target, text }) => {
            (None, Some((target, text)))
        }
        Some(SelectionReleaseGate::Pending | SelectionReleaseGate::Released) => {
            (Some(SelectionReleaseGate::Released), None)
        }
        Some(SelectionReleaseGate::Failed(message)) => {
            (Some(SelectionReleaseGate::Failed(message)), None)
        }
        None => (None, None),
    }
}

fn release_gate_after_input_release_failure(
    gate: Option<SelectionReleaseGate>,
    message: String,
) -> (Option<SelectionReleaseGate>, bool) {
    match gate {
        Some(SelectionReleaseGate::AwaitingReplacement { .. }) => {
            (Some(SelectionReleaseGate::Failed(message)), true)
        }
        Some(
            SelectionReleaseGate::Pending
            | SelectionReleaseGate::Released
            | SelectionReleaseGate::Failed(_),
        ) => (Some(SelectionReleaseGate::Failed(message)), false),
        None => (None, false),
    }
}

fn release_gate_for_replacement(
    gate: Option<SelectionReleaseGate>,
    target: TargetSnapshot,
    text: &str,
) -> (Option<SelectionReleaseGate>, ReplacementDispatch) {
    match gate {
        Some(SelectionReleaseGate::Pending | SelectionReleaseGate::AwaitingReplacement { .. }) => (
            Some(SelectionReleaseGate::AwaitingReplacement {
                target,
                text: text.to_owned(),
            }),
            ReplacementDispatch::Deferred,
        ),
        Some(SelectionReleaseGate::Failed(message)) => {
            (None, ReplacementDispatch::Blocked(message))
        }
        Some(SelectionReleaseGate::Released) | None => (None, ReplacementDispatch::Dispatched),
    }
}

fn dispatch_or_defer_selection_replacement(
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
    request_id: RequestId,
    target: TargetSnapshot,
    text: String,
    expected: Option<String>,
) -> ReplacementDispatch {
    let mut app = state.borrow_mut();
    app.replacement = Some(PendingReplacement {
        request_id,
        text: text.clone(),
        expected: expected.clone(),
    });
    let (next, dispatch) = release_gate_for_replacement(
        app.selection_release_gates.remove(&request_id),
        target,
        &text,
    );
    if let Some(next) = next {
        app.selection_release_gates.insert(request_id, next);
    }
    match dispatch {
        ReplacementDispatch::Dispatched => {
            drop(app);
            let _ = workers.input.send(&InputHostCommand::ReplaceSelection {
                request_id,
                target,
                text,
                expected,
            });
            ReplacementDispatch::Dispatched
        }
        ReplacementDispatch::Blocked(message) => {
            dispatch_runtime_event(RuntimeEvent::ReplacementBlocked { request_id });
            ReplacementDispatch::Blocked(message)
        }
        ReplacementDispatch::Deferred => ReplacementDispatch::Deferred,
    }
}

/// Shows a translation or a corrected text that could not take the place of
/// the selection, with a way to insert or copy it. Only the status line of the
/// Settings window told about it before, so the text seemed lost.
fn offer_unplaced_replacement(request_id: RequestId, reason: UiText, runtime: &RuntimeUi) -> bool {
    let mut state = runtime.state.borrow_mut();
    let Some(PendingReplacement { text, .. }) = state
        .replacement
        .take_if(|pending| pending.request_id == request_id)
    else {
        return false;
    };
    // A session of its own: if Insert fails too, the text comes back.
    let transcript = Transcript::of_text(text);
    state
        .transcripts
        .insert(transcript.session_id, transcript.clone());
    let locale = active_locale(state.ui_locale);
    drop(state);
    runtime.dictation_notice.withdraw_warning();
    runtime.insertion_notice.show(transcript, reason, locale);
    true
}

/// Makes a window a normal application window, once it has one.
///
/// Slint creates the native window on the event loop, not inside `show()`, so
/// asking for the handle on the next line always found nothing — and this
/// function quietly did nothing at all, for every window it was called on. The
/// taskbar entry, the z-order and the caption were left to whatever winit
/// happened to set.
///
/// It waits for the window instead. `spawn_local` needs the event loop, which
/// is where every caller already is.
fn configure_standard_app_window<T>(component: &T, name: &'static str)
where
    T: ComponentHandle + 'static,
{
    let weak = component.as_weak();
    if slint::spawn_local(async move {
        let Some(component) = weak.upgrade() else {
            return;
        };
        let handle = component
            .window()
            .winit_window()
            .await
            .ok()
            .as_deref()
            .and_then(native_window_handle);
        match handle {
            Some(handle) => {
                if let Err(error) = rust_platform_windows::configure_standard_window(handle) {
                    eprintln!(
                        "could not configure `{name}` as a standard application window: {error}"
                    );
                }
                rust_platform_windows::activate_window(handle);
            }
            None => eprintln!("`{name}` never received a native window handle"),
        }
    })
    .is_err()
    {
        eprintln!("could not schedule the native configuration of `{name}`");
    }
}

fn precreate_indicator(
    indicator: &RecordingIndicator,
    indicator_presenter: &OverlayPresenter,
    transparent: bool,
) {
    indicator.set_prepared(false);
    // Slint owns creation of the native HWND, but the presenter exclusively
    // owns its native visibility after this one lifetime-establishing show.
    // The window remains logically visible to Slint and parked outside the
    // virtual desktop; no production path calls Slint show/hide again.
    indicator
        .window()
        .set_position(PhysicalPosition::new(-32_000, -32_000));
    if indicator.show().is_ok() {
        let indicator = indicator.as_weak();
        let indicator_presenter = indicator_presenter.clone();
        let schedule_result = slint::spawn_local(async move {
            if let Some(indicator) = indicator.upgrade() {
                let preparation = match indicator.window().winit_window().await {
                    Ok(window) => native_window_handle(&window)
                        .ok_or_else(|| "native HWND is unavailable".to_owned())
                        .and_then(|handle| {
                            prepare_indicator_native_window(handle, transparent)?;
                            indicator_presenter.attach(handle)
                        }),
                    Err(error) => Err(format!("native window creation failed: {error}")),
                };
                indicator.set_prepared(false);
                indicator.window().request_redraw();
                if let Err(error) = preparation {
                    rust_app_core::diagnostics::log_line(&format!(
                        "recording_overlay transition=failed stage=attach error={error}"
                    ));
                }
            }
        });
        if let Err(error) = schedule_result {
            rust_app_core::diagnostics::log_line(&format!(
                "recording_overlay transition=failed stage=schedule_attach error={error}"
            ));
        }
    } else {
        rust_app_core::diagnostics::log_line(
            "recording_overlay transition=failed stage=create_native_window",
        );
    }
}

fn prepare_indicator_native_window(window_handle: u64, transparent: bool) -> Result<(), String> {
    if transparent {
        rust_platform_windows::prepare_transparent_overlay_window(window_handle)
    } else {
        rust_platform_windows::prepare_overlay_window(window_handle)
    }
}

fn show_indicator(
    indicator: &RecordingIndicator,
    indicator_presenter: &OverlayPresenter,
    transparent: bool,
    target_window_handle: Option<u64>,
) {
    indicator.set_prepared(false);
    let ticket = match indicator_presenter.begin_prepare() {
        Ok(ticket) => ticket,
        Err(error) => {
            rust_app_core::diagnostics::log_line(&format!(
                "recording_overlay transition=failed stage=begin_prepare error={error}"
            ));
            return;
        }
    };
    if let Err(error) = configure_indicator_window(indicator, transparent, target_window_handle) {
        indicator.set_prepared(false);
        indicator_presenter.abort_prepare(indicator.window(), ticket, "configure", &error);
        return;
    }
    if let Err(error) = refresh_indicator_backdrop(indicator) {
        rust_app_core::diagnostics::log_line(&format!(
            "recording_overlay backdrop=fallback generation={} error={error}",
            ticket.generation()
        ));
    }
    indicator.set_prepared(true);
    if let Err(error) = indicator_presenter.await_frame(indicator.window(), ticket) {
        indicator.set_prepared(false);
        indicator_presenter.abort_prepare(indicator.window(), ticket, "await_frame", &error);
    }
}

fn configure_indicator_window(
    indicator: &RecordingIndicator,
    transparent: bool,
    target_window_handle: Option<u64>,
) -> Result<(), String> {
    let handle = slint_window_handle(indicator.window())
        .ok_or_else(|| "native HWND is unavailable".to_owned())?;
    let style = VisualizerStyle::from_index(indicator.get_visualizer_style())
        .ok_or_else(|| "recording indicator has an unknown visualizer style".to_owned())?;
    if style.uses_transparent_window() != transparent {
        return Err(format!(
            "recording surface mismatch style={style:?} expected_transparent={} actual_transparent={transparent}",
            style.uses_transparent_window(),
        ));
    }
    let blue_glass = style == VisualizerStyle::WritingSlate
        && WritingSlateSurface::from_index(indicator.get_writing_slate_surface())
            == Some(WritingSlateSurface::BlueGlass);
    if !transparent {
        return rust_platform_windows::configure_overlay_window(handle, target_window_handle);
    }
    if blue_glass {
        rust_platform_windows::configure_blue_glass_overlay_window(handle, target_window_handle)
    } else {
        rust_platform_windows::configure_transparent_overlay_window(handle, target_window_handle)
    }
}

fn refresh_indicator_backdrop(indicator: &RecordingIndicator) -> Result<(), String> {
    if VisualizerStyle::from_index(indicator.get_visualizer_style())
        != Some(VisualizerStyle::WritingSlate)
        || WritingSlateSurface::from_index(indicator.get_writing_slate_surface())
            != Some(WritingSlateSurface::BlueGlass)
    {
        return Ok(());
    }

    indicator.set_writing_slate_glass_backdrop(Image::default());
    let Some(handle) = slint_window_handle(indicator.window()) else {
        return Err("native HWND is unavailable for backdrop capture".to_owned());
    };
    match rust_platform_windows::capture_blurred_cloaked_overlay_backdrop(handle, 1) {
        Ok(backdrop)
            if backdrop.rgba.len() == backdrop.width as usize * backdrop.height as usize * 4 =>
        {
            let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &backdrop.rgba,
                backdrop.width,
                backdrop.height,
            );
            indicator.set_writing_slate_glass_backdrop(Image::from_rgba8(pixels));
            Ok(())
        }
        Ok(_) => Err("captured recording-indicator backdrop has invalid length".to_owned()),
        Err(error) => Err(format!(
            "could not capture recording-indicator backdrop: {error}"
        )),
    }
}

fn configure_indicator_native_window(
    window_handle: u64,
    target_window_handle: Option<u64>,
    transparent: bool,
) -> bool {
    if transparent {
        rust_platform_windows::configure_transparent_overlay_window(
            window_handle,
            target_window_handle,
        )
    } else {
        rust_platform_windows::configure_overlay_window(window_handle, target_window_handle)
    }
    .is_ok()
}

fn slint_window_handle(window: &slint::Window) -> Option<u64> {
    window.with_winit_window(native_window_handle).flatten()
}

fn native_window_handle(window: &slint::winit_030::winit::window::Window) -> Option<u64> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as u64),
        _ => None,
    }
}

/// Ends a download, whatever ended it.
///
/// The worker has several ways of saying "this model is no longer coming down
/// the wire": installed, ready, selected, or failed. Clearing on only one of
/// them leaves the row claiming to be busy forever.
fn finish_download(state: &Rc<RefCell<AppState>>, catalog_id: &str) -> bool {
    state.borrow_mut().downloads.remove(catalog_id).is_some()
}

/// How many dictations the History page asks for.
///
/// It asked for five, and then the page said "5 kept" as though that were the
/// whole of it. The list scrolls, so the only thing more rows cost is the size
/// of one message — and this is every entry the worker keeps
/// (`MAX_HISTORY_ENTRIES` in the speech worker), so the page is now showing all
/// of them rather than a window onto them.
pub(crate) const HISTORY_LIMIT: usize = 250;

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(all(test, feature = "screen-translation"))]
mod screen_translation_edit_borrow_tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::{PhysicalRect, RequestId, ScreenBlockId, ScreenTextBlock, SourceContext};

    use super::{
        ScreenTranslationCoordinator, ScreenTranslationDocument, expire_screen_translation_pixels,
        save_screen_translation_edit,
    };

    #[test]
    fn saving_an_edit_releases_the_mutable_coordinator_borrow_before_refresh_reads() {
        let request_id = RequestId::new();
        let block_id = ScreenBlockId::from("block-1");
        let crop = Arc::new(
            RgbaFrame::try_new(
                PhysicalRect {
                    x: 3_002,
                    y: 313,
                    width: 1,
                    height: 1,
                },
                4,
                vec![0, 0, 0, 255],
            )
            .unwrap(),
        );
        let document = ScreenTranslationDocument::new(
            request_id,
            crop,
            vec![ScreenTextBlock {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: block_id.clone(),
                source_text: "Cooldown".to_owned(),
                bounds: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                fragments: Vec::new(),
                confidence_milli: 900,
                ocr_readings_disagree: false,
            }],
            SourceContext::default(),
            1,
            2,
        )
        .unwrap();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        coordinator.borrow_mut().insert_document(document);

        let revision = save_screen_translation_edit(
            &coordinator,
            request_id,
            &block_id,
            0,
            "Перезарядка".to_owned(),
        )
        .unwrap();

        assert_eq!(revision, 1);
        assert_eq!(
            coordinator.borrow().copy_text(request_id).unwrap(),
            "Перезарядка"
        );
    }

    #[test]
    fn expiry_dispatches_each_released_request_to_the_view_layer() {
        let request_id = RequestId::new();
        let crop = Arc::new(
            RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                4,
                vec![0, 0, 0, 255],
            )
            .unwrap(),
        );
        let document = ScreenTranslationDocument::new(
            request_id,
            crop,
            vec![ScreenTextBlock {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("block-1"),
                source_text: "Source".to_owned(),
                bounds: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                fragments: Vec::new(),
                confidence_milli: 900,
                ocr_readings_disagree: false,
            }],
            SourceContext::default(),
            1,
            2,
        )
        .unwrap();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        coordinator.borrow_mut().insert_document(document);
        let mut notified = Vec::new();

        let released = expire_screen_translation_pixels(&coordinator, 2, |expired| {
            notified.push(expired);
        });

        assert_eq!(released, 1);
        assert_eq!(notified, vec![request_id]);
    }
}

#[cfg(test)]
mod selection_release_gate_tests {
    use rust_protocol::TargetSnapshot;

    use super::{
        ReplacementDispatch, SelectionReleaseGate, TranslationDelivery,
        release_gate_after_input_release, release_gate_after_input_release_failure,
        release_gate_for_replacement,
    };

    #[test]
    fn a_changed_value_requires_review_before_automatic_delivery() {
        for delivery in [TranslationDelivery::Replace, TranslationDelivery::Copy] {
            assert_eq!(
                delivery.for_selection_result("one line", true),
                TranslationDelivery::Preview
            );
            assert_eq!(delivery.for_selection_result("one line", false), delivery);
        }
        assert_eq!(
            TranslationDelivery::Preview.for_selection_result("one line", true),
            TranslationDelivery::Preview
        );
    }

    #[test]
    fn multiline_selection_replacement_uses_preview_without_disabling_copy() {
        for separator in ['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'] {
            let translation = format!("first{separator}second");
            assert_eq!(
                TranslationDelivery::Replace.for_selection_result(&translation, false),
                TranslationDelivery::Preview
            );
            assert_eq!(
                TranslationDelivery::Copy.for_selection_result(&translation, false),
                TranslationDelivery::Copy
            );
            assert_eq!(
                TranslationDelivery::Copy.for_selection_result(&translation, true),
                TranslationDelivery::Preview
            );
        }
    }

    #[test]
    fn replacement_is_deferred_until_the_physical_chord_is_released() {
        let target = TargetSnapshot {
            window_handle: 42,
            process_id: 7,
            thread_id: 8,
            keyboard_layout: 9,
            ..TargetSnapshot::default()
        };
        let (gate, dispatch) =
            release_gate_for_replacement(Some(SelectionReleaseGate::Pending), target, "translated");
        assert_eq!(dispatch, ReplacementDispatch::Deferred);

        let (next, deferred) = release_gate_after_input_release(gate);
        assert!(next.is_none());
        assert_eq!(deferred, Some((target, "translated".to_owned())));
    }

    #[test]
    fn released_chord_dispatches_without_an_extra_wait() {
        let (gate, dispatch) = release_gate_for_replacement(
            Some(SelectionReleaseGate::Released),
            TargetSnapshot::default(),
            "translated",
        );
        assert!(gate.is_none());
        assert_eq!(dispatch, ReplacementDispatch::Dispatched);
    }

    #[test]
    fn failed_release_never_dispatches_delayed_input() {
        let (gate, dispatch) = release_gate_for_replacement(
            Some(SelectionReleaseGate::Failed("still held".to_owned())),
            TargetSnapshot::default(),
            "translated",
        );
        assert!(gate.is_none());
        assert_eq!(
            dispatch,
            ReplacementDispatch::Blocked("still held".to_owned())
        );
    }

    #[test]
    fn late_release_failure_does_not_resurrect_a_completed_preview_gate() {
        let (gate, had_deferred_replacement) =
            release_gate_after_input_release_failure(None, "still held".to_owned());
        assert!(gate.is_none());
        assert!(!had_deferred_replacement);
    }
}

#[cfg(test)]
mod provider_path_readiness_tests {
    use rust_protocol::{
        ModelSummary, SpeechOutputMode, TranscriptionProviderEntry, TranscriptionProviderStatus,
        TranslationProviderStatus,
    };

    use super::{AppState, SavedSettings, SpeechBackend};

    fn state() -> AppState {
        AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        )
    }

    fn speech_status(id: &str, position: usize, available: bool) -> TranscriptionProviderStatus {
        TranscriptionProviderStatus {
            id: id.to_owned(),
            position,
            enabled: true,
            available,
            detail: String::new(),
            has_credential: id != "local",
            credential_hint: None,
            ..TranscriptionProviderStatus::default()
        }
    }

    fn translation_status(id: &str, position: usize, available: bool) -> TranslationProviderStatus {
        TranslationProviderStatus {
            id: id.to_owned(),
            position,
            enabled: true,
            available,
            detail: String::new(),
            has_credential: id != "local",
            credential_hint: None,
        }
    }

    fn local_model(supports_speech_translation: bool) -> ModelSummary {
        ModelSummary {
            catalog_id: "whisper-large-v3-turbo".to_owned(),
            display_name: "Whisper".to_owned(),
            description: String::new(),
            size_bytes: 1,
            installed: true,
            selected: true,
            recommended: true,
            supports_speech_translation,
        }
    }

    fn configured(id: &str) -> TranscriptionProviderEntry {
        TranscriptionProviderEntry {
            id: id.to_owned(),
            enabled: true,
            endpoint: None,
            model: None,
            account: None,
        }
    }

    #[test]
    fn a_released_shortcut_still_expects_audio_finalization_after_listening() {
        let now = std::time::Instant::now();
        let session = rust_protocol::SessionId::new();
        let mut state = state();
        state.indicator_session = Some(session);
        state.expect_speech_capture_reply(session, super::SpeechCaptureReply::Listening, now);
        state.expect_speech_capture_reply(
            session,
            super::SpeechCaptureReply::Processing,
            now + std::time::Duration::from_secs(3),
        );

        state.acknowledge_speech_capture_reply(session, super::SpeechCaptureReply::Listening);
        let deadline = now + super::SPEECH_CAPTURE_REPLY_DEADLINE;
        assert_eq!(state.stalled_speech_capture(deadline), Some(session));

        state.acknowledge_speech_capture_reply(session, super::SpeechCaptureReply::Processing);
        assert!(state.stalled_speech_capture(deadline).is_none());
    }

    #[test]
    fn a_stale_capture_acknowledgement_cannot_disarm_the_current_deadline() {
        let now = std::time::Instant::now();
        let session = rust_protocol::SessionId::new();
        let mut state = state();
        state.indicator_session = Some(session);
        state.expect_speech_capture_reply(session, super::SpeechCaptureReply::Listening, now);

        state.acknowledge_speech_capture_reply(
            rust_protocol::SessionId::new(),
            super::SpeechCaptureReply::Listening,
        );
        let deadline = now + super::SPEECH_CAPTURE_REPLY_DEADLINE;
        assert_eq!(state.stalled_speech_capture(deadline), Some(session));

        state.acknowledge_speech_capture_reply(session, super::SpeechCaptureReply::Listening);
        assert!(state.stalled_speech_capture(deadline).is_none());
    }

    #[test]
    fn cloud_only_speech_needs_the_worker_but_not_the_local_model() {
        let mut state = state();
        state.transcription_providers = vec![speech_status("groq", 0, true)];
        assert!(!state.speech_path_ready());

        state.speech_worker_ready = true;
        assert!(state.speech_path_ready());
        assert!(!state.speech_waits_for_local());
    }

    #[test]
    fn local_first_speech_waits_for_the_local_model() {
        let mut state = state();
        state.speech_worker_ready = true;
        state.transcription_providers = vec![
            speech_status("local", 0, true),
            speech_status("groq", 1, true),
        ];
        assert!(!state.speech_path_ready());
        assert!(state.speech_waits_for_local());

        state.speech_ready = true;
        assert!(state.speech_path_ready());
    }

    #[test]
    fn manually_unloaded_speech_can_start_and_reload_without_being_reported_ready() {
        let mut state = state();
        state.speech_worker_ready = true;
        state.speech_reload_on_next_use = true;

        assert!(!state.speech_path_ready());
        assert!(state.speech_path_can_start());
    }

    #[test]
    fn an_unavailable_cloud_only_route_does_not_fall_through_to_disabled_local() {
        let mut state = state();
        state.speech_worker_ready = true;
        state.speech_ready = true;
        state.transcription_providers = vec![speech_status("groq", 0, false)];
        assert!(!state.speech_path_ready());
        assert!(!state.speech_waits_for_local());
    }

    #[test]
    fn groq_can_translate_speech_even_when_the_local_model_cannot() {
        let mut state = state();
        state.models = vec![local_model(false)];
        state.transcription_chain = vec![configured("groq")];

        assert!(state.speech_translation_supported());
    }

    #[test]
    fn transcription_only_services_do_not_unlock_speech_translation() {
        let mut state = state();
        state.models = vec![local_model(false)];
        state.transcription_chain = vec![configured("deepgram"), configured("azure")];

        assert!(!state.speech_translation_supported());
    }

    #[test]
    fn cloud_only_translation_needs_the_worker_but_not_the_local_model() {
        let mut state = state();
        state.translation_providers = vec![translation_status("deepl", 0, true)];
        assert!(!state.translation_path_ready());

        state.translation_worker_ready = true;
        state.translation_prepare_deferred = true;
        assert!(state.translation_path_ready());
        assert!(state.translation_path_can_start());
        assert!(!state.translation_waits_for_local());
    }

    #[test]
    fn manually_unloaded_translation_can_start_and_reload_without_being_reported_ready() {
        let mut state = state();
        state.translation_worker_ready = true;
        state.translation_reload_on_next_use = true;

        assert!(!state.translation_path_ready());
        assert!(state.translation_path_can_start());
    }

    #[test]
    fn an_unavailable_text_service_does_not_use_a_disabled_local_model() {
        let mut state = state();
        state.translation_worker_ready = true;
        state.translation_ready = true;
        state.translation_providers = vec![translation_status("deepl", 0, false)];
        assert!(!state.translation_path_ready());
        assert!(!state.translation_waits_for_local());
    }
}

#[cfg(test)]
mod hotkey_ack_tests {
    use rust_protocol::{
        HotkeyAction, HotkeyFailure, HotkeyRejection, HotkeySpec, RequestId, SpeechOutputMode,
    };

    use super::{
        AppState, SavedSettings, SpeechBackend, commit_hotkeys_if_pending,
        reject_hotkeys_if_pending, settings_document,
    };

    fn state() -> AppState {
        AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        )
    }

    #[test]
    fn a_rejected_binding_is_never_promoted_to_persisted_state() {
        let mut state = state();
        let committed = state.hotkeys.clone();
        let mut proposed = committed.clone();
        proposed.binding_mut(HotkeyAction::Translate).spec = HotkeySpec::control_alt(b'G' as u16);
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, proposed));

        assert!(reject_hotkeys_if_pending(
            &mut state,
            operation_id,
            Some(HotkeyAction::Translate),
            HotkeyRejection::RegistrationFailed,
        ));
        assert_eq!(state.hotkeys, committed);
        assert!(state.pending_hotkeys.is_none());
        assert_eq!(
            state.hotkey_errors.get(&HotkeyAction::Translate),
            Some(&HotkeyRejection::RegistrationFailed)
        );
    }

    fn refused(action: HotkeyAction) -> HotkeyFailure {
        HotkeyFailure {
            action,
            reason: HotkeyRejection::RegistrationFailed,
            message: "Windows refused the shortcut (error 1409).".to_owned(),
        }
    }

    #[test]
    fn only_the_matching_ack_promotes_the_requested_configuration() {
        let mut state = state();
        let mut proposed = state.hotkeys.clone();
        proposed.binding_mut(HotkeyAction::Translate).enabled = true;
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, proposed.clone()));

        assert!(!commit_hotkeys_if_pending(
            &mut state,
            RequestId::new(),
            proposed.clone(),
            &[],
        ));
        assert!(
            state.pending_hotkeys.is_some(),
            "a stale ack keeps the wait"
        );
        assert!(commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            proposed.clone(),
            &[],
        ));
        assert_eq!(state.hotkeys, proposed);
        assert_eq!(state.registered_hotkeys, proposed);
        assert!(state.translation_enabled);
        assert!(state.hotkey_errors.is_empty());
    }

    /// The machine this was found on: another application holds Ctrl+Alt+P.
    #[test]
    fn a_chord_windows_refuses_at_start_up_stays_chosen_and_is_saved_enabled() {
        let mut state = state();
        let chosen = state.hotkeys.clone();
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, chosen.clone()));
        let mut registered = chosen.clone();
        registered.pause_resume.enabled = false;

        assert!(commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            registered,
            &[refused(HotkeyAction::PauseResume)],
        ));

        assert_eq!(state.hotkeys, chosen, "the user's choice is not rewritten");
        assert!(!state.registered_hotkeys.pause_resume.enabled);
        assert_eq!(
            state.hotkey_errors.get(&HotkeyAction::PauseResume),
            Some(&HotkeyRejection::RegistrationFailed)
        );
        let saved = settings_document::SavedSettings::from_state(&state);
        assert!(saved.hotkeys.pause_resume.enabled);
        assert_eq!(rust_app_core::hotkeys::validate(&saved.hotkeys), Ok(()));
    }

    #[test]
    fn after_a_refused_start_up_chord_pause_can_be_moved_to_a_free_one() {
        let mut state = state();
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, state.hotkeys.clone()));
        let mut registered = state.hotkeys.clone();
        registered.pause_resume.enabled = false;
        commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            registered,
            &[refused(HotkeyAction::PauseResume)],
        );

        // What the shortcut editor builds when the user records Ctrl+Alt+O.
        let mut edited = state.hotkeys.clone();
        edited.pause_resume.spec = HotkeySpec::control_alt(u16::from(b'O'));
        assert_eq!(rust_app_core::hotkeys::validate(&edited), Ok(()));

        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, edited.clone()));
        assert!(commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            edited.clone(),
            &[],
        ));
        assert_eq!(state.hotkeys, edited);
        assert!(state.registered_hotkeys.pause_resume.enabled);
        assert!(state.hotkey_errors.is_empty());
    }

    #[test]
    fn a_refused_edit_keeps_the_previous_choice_and_other_edits_still_land() {
        let mut state = state();
        let before = state.hotkeys.clone();
        let mut requested = before.clone();
        requested.correct_layout.spec = HotkeySpec::control_alt(u16::from(b'L'));
        requested.insert_last.spec = HotkeySpec::control_alt(u16::from(b'B'));
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, requested.clone()));
        // The input host kept the old layout chord live and moved insert-last.
        let mut registered = requested.clone();
        registered.correct_layout = before.correct_layout;

        assert!(commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            registered,
            &[refused(HotkeyAction::CorrectLayout)],
        ));

        assert_eq!(state.hotkeys.correct_layout, before.correct_layout);
        assert_eq!(state.hotkeys.insert_last, requested.insert_last);
        assert!(state.layout_enabled);
    }

    #[test]
    fn refusing_the_translate_chord_does_not_switch_the_feature_off() {
        let mut state = state();
        state.hotkeys.translate.enabled = true;
        state.translation_enabled = true;
        let chosen = state.hotkeys.clone();
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, chosen.clone()));
        let mut registered = chosen;
        registered.translate.enabled = false;

        commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            registered,
            &[refused(HotkeyAction::Translate)],
        );

        assert!(state.translation_enabled);
        assert!(state.hotkeys.translate.enabled);
    }

    #[test]
    fn chosen_chords_survive_a_restart_after_a_start_up_refusal() {
        let mut state = state();
        state.hotkeys.dictate.spec = HotkeySpec::control_alt(u16::from(b'D'));
        state.hotkeys.insert_last.spec = HotkeySpec::control_alt(u16::from(b'I'));
        let chosen = state.hotkeys.clone();
        let operation_id = RequestId::new();
        state.pending_hotkeys = Some((operation_id, chosen.clone()));
        let mut registered = chosen.clone();
        registered.pause_resume.enabled = false;
        commit_hotkeys_if_pending(
            &mut state,
            operation_id,
            registered,
            &[refused(HotkeyAction::PauseResume)],
        );

        let document =
            serde_json::to_vec_pretty(&settings_document::SavedSettings::from_state(&state))
                .unwrap();
        let reloaded = settings_document::parse_settings(&document);

        assert_eq!(reloaded.hotkeys, chosen);
    }
}

#[cfg(test)]
mod insert_last_tests {
    use rust_protocol::{SessionId, SpeechOutputMode, TargetSnapshot, Transcript};

    use super::{AppState, InsertLastResolution};

    fn transcript(session_id: SessionId, text: &str) -> Transcript {
        Transcript {
            session_id,
            text: text.to_owned(),
            language: "ru".to_owned(),
            audio_duration_ms: 500,
            processing_duration_ms: 100,
            provider: None,
            latency: Default::default(),
        }
    }

    fn target(window_handle: u64) -> TargetSnapshot {
        TargetSnapshot {
            window_handle,
            process_id: 7,
            thread_id: 8,
            keyboard_layout: 9,
            ..TargetSnapshot::default()
        }
    }

    #[test]
    fn speech_clear_is_not_undone_by_translation_failure() {
        let mut app = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        let id = SessionId::new();
        app.registry.begin(id, 1).unwrap();
        app.registry.end(id).unwrap();
        app.registry
            .complete(id, transcript(id, "deleted speech"))
            .unwrap();
        app.transcripts.insert(id, transcript(id, "deleted speech"));
        app.latest_history_session = Some(id);
        app.history_clear = Some(super::HistoryClear::default());
        app.pending_insert_last = Some(super::PendingInsertLast {
            session_id: Some(id),
            target: target(42),
        });
        let state = std::rc::Rc::new(std::cell::RefCell::new(app));
        let settings = slint::Weak::<super::SettingsWindow>::default();
        super::record_history_clear_answer(&settings, &state, super::HistoryOwner::Speech, None);
        super::record_history_clear_answer(
            &settings,
            &state,
            super::HistoryOwner::Translation,
            Some("translation file busy".into()),
        );
        let mut app = state.borrow_mut();
        assert!(app.latest_transcript().is_none());
        assert!(app.pending_insert_last.is_none());
        assert!(matches!(
            app.request_insert_last(target(42)),
            InsertLastResolution::Unavailable(_)
        ));
    }

    #[test]
    fn new_completion_after_speech_clear_survives_later_translation_ack() {
        let mut app = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        app.history_clear = Some(super::HistoryClear::default());
        let state = std::rc::Rc::new(std::cell::RefCell::new(app));
        let settings = slint::Weak::<super::SettingsWindow>::default();
        super::record_history_clear_answer(&settings, &state, super::HistoryOwner::Speech, None);
        let id = SessionId::new();
        {
            let mut app = state.borrow_mut();
            app.registry.begin(id, 2).unwrap();
            app.registry.end(id).unwrap();
            app.registry
                .complete(id, transcript(id, "new speech"))
                .unwrap();
        }
        super::record_history_clear_answer(
            &settings,
            &state,
            super::HistoryOwner::Translation,
            None,
        );
        assert_eq!(
            state.borrow().latest_transcript().map(|t| t.text.as_str()),
            Some("new speech")
        );
    }

    #[test]
    fn successful_history_clear_removes_insert_last_and_pending_insertion() {
        let state = std::rc::Rc::new(std::cell::RefCell::new(AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        )));
        let completed = SessionId::new();
        {
            let mut app = state.borrow_mut();
            app.registry.begin(completed, 1).unwrap();
            app.registry.end(completed).unwrap();
            let old = transcript(completed, "removed text");
            app.registry.complete(completed, old.clone()).unwrap();
            app.transcripts.insert(completed, old);
            app.latest_history_session = Some(completed);
            app.pending_insert_last = Some(super::PendingInsertLast {
                session_id: Some(completed),
                target: target(42),
            });
            app.history_clear = Some(super::HistoryClear::default());
        }
        let settings = slint::Weak::<super::SettingsWindow>::default();
        super::record_history_clear_answer(
            &settings,
            &state,
            super::HistoryOwner::Translation,
            None,
        );
        assert!(
            state.borrow().latest_transcript().is_some(),
            "wait for speech acknowledgement"
        );
        super::record_history_clear_answer(&settings, &state, super::HistoryOwner::Speech, None);
        let mut app = state.borrow_mut();
        assert!(
            app.latest_transcript().is_none(),
            "clear must include the session registry"
        );
        assert!(matches!(
            app.request_insert_last(target(42)),
            InsertLastResolution::Unavailable(_)
        ));
        assert!(app.pending_insert_last.is_none());
    }

    #[test]
    fn processing_latest_session_never_falls_back_to_previous_text() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        let completed = SessionId::new();
        state.registry.begin(completed, 1).unwrap();
        state.registry.end(completed).unwrap();
        let old = transcript(completed, "предыдущий текст");
        state.registry.complete(completed, old.clone()).unwrap();
        state.transcripts.insert(completed, old);
        state.latest_history_session = Some(completed);

        let processing = SessionId::new();
        state.registry.begin(processing, 2).unwrap();
        state.registry.end(processing).unwrap();

        let requested_target = target(42);
        let resolution = state.request_insert_last(requested_target);
        assert!(matches!(
            resolution,
            InsertLastResolution::Await(session_id) if session_id == processing
        ));
        let pending = state.pending_insert_last.as_ref().unwrap();
        assert_eq!(pending.session_id, Some(processing));
        assert_eq!(pending.target, requested_target);
    }

    #[test]
    fn completed_latest_session_is_inserted_directly() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        let session_id = SessionId::new();
        state.registry.begin(session_id, 1).unwrap();
        state.registry.end(session_id).unwrap();
        let latest = transcript(session_id, "последний текст");
        state.registry.complete(session_id, latest.clone()).unwrap();
        state.transcripts.insert(session_id, latest);

        let resolution = state.request_insert_last(target(42));
        assert!(matches!(
            resolution,
            InsertLastResolution::Insert(transcript)
                if transcript.session_id == session_id && transcript.text == "последний текст"
        ));
    }

    #[test]
    fn failed_latest_session_falls_back_to_last_completed_transcript() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        let completed = SessionId::new();
        state.registry.begin(completed, 1).unwrap();
        state.registry.end(completed).unwrap();
        state
            .registry
            .complete(completed, transcript(completed, "последний успешный"))
            .unwrap();

        let failed = SessionId::new();
        state.registry.begin(failed, 2).unwrap();
        state.registry.end(failed).unwrap();
        state.registry.fail(failed).unwrap();

        let resolution = state.request_insert_last(target(42));
        assert!(matches!(
            resolution,
            InsertLastResolution::Insert(transcript)
                if transcript.session_id == completed
                    && transcript.text == "последний успешный"
        ));
    }

    #[test]
    fn cancelled_latest_session_falls_back_to_last_completed_transcript() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            super::SpeechBackend::Cpu,
            &super::SavedSettings::default(),
        );
        let completed = SessionId::new();
        state.registry.begin(completed, 1).unwrap();
        state.registry.end(completed).unwrap();
        state
            .registry
            .complete(completed, transcript(completed, "последний успешный"))
            .unwrap();

        let cancelled = SessionId::new();
        state.registry.begin(cancelled, 2).unwrap();
        state.registry.cancel(cancelled).unwrap();

        let resolution = state.request_insert_last(target(42));
        assert!(matches!(
            resolution,
            InsertLastResolution::Insert(transcript)
                if transcript.session_id == completed
                    && transcript.text == "последний успешный"
        ));
    }
}

#[cfg(test)]
mod audio_level_coalescing_tests {
    use rust_protocol::SessionId;

    use super::{AudioLevelFrame, RuntimeEvent, record_audio_level, take_audio_level};

    #[test]
    fn only_the_newest_frame_survives_and_one_wake_up_covers_a_burst() {
        let session_id = SessionId::new();
        let frame = |peak: f32| AudioLevelFrame {
            instance_id: 7,
            session_id,
            peak,
            spectrum: vec![peak; 32],
        };

        assert!(matches!(
            record_audio_level(frame(0.1)),
            Some(RuntimeEvent::SpeechAudioLevel { instance_id: 7 })
        ));
        // The UI thread has not run yet, so these must not queue more work.
        assert!(record_audio_level(frame(0.2)).is_none());
        assert!(record_audio_level(frame(0.3)).is_none());

        let taken = take_audio_level().expect("a frame is waiting");
        assert!((taken.peak - 0.3).abs() < f32::EPSILON);
        assert!(take_audio_level().is_none());

        // Once consumed, the next frame queues its own wake-up again.
        assert!(record_audio_level(frame(0.4)).is_some());
        assert!(take_audio_level().is_some_and(|frame| (frame.peak - 0.4).abs() < f32::EPSILON));
    }
}

#[cfg(test)]
mod compact_model_install_tests {
    use std::time::Instant;

    use rust_protocol::{
        RequestId, TranslationFailureKind, TranslationFailureReport, TranslationLanguage,
        TranslationLanguagePolicy, TranslationModelSummary, TranslationTier,
    };

    use super::{
        CompactInstallOffer, PendingTranslation, QueuedModelMatch, QueuedModelTranslation,
        TranslationOrigin, required_compact_install, take_matching_queued_model_translation,
    };

    fn model(installed: bool) -> TranslationModelSummary {
        TranslationModelSummary {
            catalog_id: "firefox-de-en-v3".to_owned(),
            display_name: "German ↔ English".to_owned(),
            description: "Compact".to_owned(),
            tier: TranslationTier::Compact,
            languages: vec![TranslationLanguage::English, TranslationLanguage::German],
            size_bytes: 1,
            installed,
            selected: false,
            recommended: false,
            license: "MPL-2.0".to_owned(),
        }
    }

    fn missing_report() -> TranslationFailureReport {
        TranslationFailureReport {
            kind: TranslationFailureKind::LocalModelMissing,
            provider_id: None,
            retry_after_ms: None,
            required_catalog_id: Some("firefox-de-en-v3".to_owned()),
            detail: String::new(),
            attempts: Vec::new(),
        }
    }

    #[test]
    fn an_explicit_missing_compact_pack_can_be_installed_and_retried_once() {
        let models = vec![model(false)];
        assert_eq!(
            required_compact_install(&missing_report(), &models, false),
            Some(CompactInstallOffer {
                catalog_id: "firefox-de-en-v3".to_owned(),
                display_name: "German ↔ English".to_owned(),
                size_bytes: 1,
            })
        );
        assert_eq!(
            required_compact_install(&missing_report(), &models, true),
            None
        );
    }

    #[test]
    fn installed_or_untyped_failures_never_start_an_install() {
        let installed = vec![model(true)];
        assert_eq!(
            required_compact_install(&missing_report(), &installed, false),
            None
        );

        let mut failure = missing_report();
        failure.kind = TranslationFailureKind::Internal;
        assert_eq!(
            required_compact_install(&failure, &[model(false)], false),
            None
        );
    }

    #[test]
    fn dismissing_an_offer_allows_the_next_missing_pack_request_to_offer_again() {
        let first_request = RequestId::new();
        let mut queued = Some(QueuedModelTranslation {
            catalog_id: "firefox-de-en-v3".to_owned(),
            request_id: first_request,
            model_wait_deadline: None,
            pending: PendingTranslation {
                origin: TranslationOrigin::Translator,
                source_text: "Hallo".to_owned(),
                source_language: None,
                target_language: None,
                language_policy: TranslationLanguagePolicy {
                    primary: TranslationLanguage::English,
                    secondary: TranslationLanguage::German,
                },
                started: Instant::now(),
                request_started_unix_ms: 0,
                first_partial_shown: false,
                stable_paragraphs: None,
            },
        });

        let dismissed = take_matching_queued_model_translation(
            &mut queued,
            QueuedModelMatch::Request(first_request),
        );

        assert!(dismissed.is_some());
        assert!(queued.is_none());
        assert!(
            required_compact_install(&missing_report(), &[model(false)], queued.is_some())
                .is_some()
        );
    }
}

#[cfg(all(test, feature = "screen-translation"))]
mod translation_failure_transition_tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
        time::Instant,
    };

    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::{
        PhysicalRect, RequestId, ScreenBlockId, ScreenTextBlock, SourceContext,
        TranslationLanguagePolicy,
    };

    use super::{
        CompactInstallOffer, PendingTranslation, ScreenTranslationCancellation,
        ScreenTranslationCoordinator, ScreenTranslationDocument, TranslationOrigin,
        TranslationPreview, TranslationPreviewRegistry, TranslationPreviewSlot,
        apply_screen_image_snapshot, cloak_compact_previews_owned,
        close_screen_translation_request, completed_screen_result_snapshot,
        finish_cancelled_screen_translation, finish_screen_translation_failure,
        save_screen_translation_edit, screen_result_provider_notice,
        screen_translation::ScreenTranslationBegin, show_translation_preview_at,
        take_pending_translation_install_offer, take_superseded_screen_compact,
        take_terminal_compact_for_screen_result,
    };
    use crate::{
        localization::UiLocale,
        overlay_presenter::test_utils::{
            attached_presenter, prepare_without_native, presented_presenter,
        },
        translation_view::retire_translation_preview,
    };

    fn recognized_request(
        coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
        request_id: RequestId,
    ) -> PhysicalRect {
        recognized_request_with_sources(coordinator, request_id, &["Recognized screen text"])
    }

    fn recognized_request_with_sources(
        coordinator: &Rc<RefCell<ScreenTranslationCoordinator>>,
        request_id: RequestId,
        sources: &[&str],
    ) -> PhysicalRect {
        let anchor = PhysicalRect {
            x: 1909,
            y: 611,
            width: 1,
            height: 1,
        };
        let crop = Arc::new(RgbaFrame::try_new(anchor, 4, vec![0, 0, 0, 255]).unwrap());
        let document = ScreenTranslationDocument::new(
            request_id,
            crop,
            sources
                .iter()
                .enumerate()
                .map(|(i, &source)| ScreenTextBlock {
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from(format!("block-{}", i + 1)),
                    source_text: source.to_owned(),
                    bounds: PhysicalRect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                    fragments: Vec::new(),
                    confidence_milli: 937,
                    ocr_readings_disagree: false,
                })
                .collect(),
            SourceContext::default(),
            1,
            2,
        )
        .unwrap();
        let mut coordinator = coordinator.borrow_mut();
        assert!(matches!(
            coordinator.begin(request_id),
            ScreenTranslationBegin::Started(_)
        ));
        assert!(coordinator.selected(request_id, anchor));
        assert_eq!(coordinator.recognized(request_id), Some(anchor));
        coordinator.insert_document(document);
        anchor
    }

    #[test]
    fn screen_failure_returns_source_and_releases_borrows_before_the_next_request() {
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let failed_request = RequestId::new();
        let anchor = recognized_request(&coordinator, failed_request);
        assert!(coordinator.borrow().has_active_work());

        assert_eq!(
            finish_screen_translation_failure(&coordinator, failed_request, None),
            Some((anchor, "Recognized screen text".to_owned())),
        );
        assert!(!coordinator.borrow().has_active_work());

        let next_request = RequestId::new();
        recognized_request(&coordinator, next_request);
        assert!(coordinator.borrow().has_active_work());
        assert_eq!(coordinator.borrow().anchor(next_request), Some(anchor));
    }

    #[test]
    fn failed_screen_retry_keeps_the_manual_translation_from_the_saved_capture() {
        use crate::{
            screen_result_window::ScreenResultWindowSlot,
            screenshot_store::{ScreenshotRetention, ScreenshotStore},
        };
        use rust_protocol::{
            BlockCompletion, TranslatedScreenBlock, TranslationBackendCapabilities,
            TranslationLanguage,
        };
        use slint::Model;

        const MANUAL_TRANSLATION: &str = "Поправка пользователя";
        let languages = (TranslationLanguage::English, TranslationLanguage::Russian);
        let capture = RequestId::new();
        let edited = ScreenBlockId::from("block-1");
        let unresolved = ScreenBlockId::from("block-2");
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let anchor = recognized_request_with_sources(&coordinator, capture, &["Alpha", "Bravo"]);
        coordinator
            .borrow_mut()
            .apply_completed(
                capture,
                0,
                vec![
                    TranslatedScreenBlock {
                        block_id: edited.clone(),
                        translated_text: "Альфа".into(),
                        completion: BlockCompletion::Completed,
                        failure_message: None,
                    },
                    TranslatedScreenBlock {
                        block_id: unresolved.clone(),
                        translated_text: String::new(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some("operation_deadline".into()),
                    },
                ],
                languages.0,
                languages.1,
                TranslationBackendCapabilities::limited(),
            )
            .unwrap();
        let (initial, _, _) = completed_screen_result_snapshot(&coordinator, capture).unwrap();
        let edited_revision = save_screen_translation_edit(
            &coordinator,
            capture,
            &edited,
            initial.revision,
            MANUAL_TRANSLATION.into(),
        )
        .unwrap();
        let saved = coordinator.borrow().finished_snapshot(capture).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let store =
            ScreenshotStore::open(directory.path(), ScreenshotRetention::default()).unwrap();
        assert!(
            store
                .persist_snapshot(&saved, Some(languages))
                .unwrap()
                .is_some()
        );
        drop(coordinator);

        let archived = store
            .load_latest_result(saved.created_unix_ms)
            .unwrap()
            .unwrap();
        let restored = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let reopened = restored
            .borrow_mut()
            .restore_document(archived.document, archived.direction);
        assert_eq!(reopened, capture);
        let (retry, _) = restored
            .borrow_mut()
            .begin_retry(reopened, edited_revision, saved.created_unix_ms)
            .unwrap();
        assert_ne!(retry, reopened);
        let (_, input, _) = restored.borrow().translation_input(retry).unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].block_id, unresolved);

        i_slint_backend_testing::init_no_event_loop();
        let slot = ScreenResultWindowSlot::test_slot(retry, 0);
        let window = &slot.window;
        window.set_screen_view_mode(0);
        apply_screen_image_snapshot(
            &slot,
            &restored.borrow().display_snapshot(retry).unwrap(),
            true,
            false,
            Default::default(),
        )
        .unwrap();
        assert!(window.get_screen_translating());

        assert_eq!(
            finish_screen_translation_failure(&restored, retry, None)
                .unwrap()
                .0,
            anchor
        );
        let (result, source, target) = restored.borrow().result_snapshot(retry).unwrap();
        assert_eq!(result.capture_id, capture);
        assert_eq!((source, target), languages);
        assert_eq!(
            result.blocks[0].copyable_translation(),
            Some(MANUAL_TRANSLATION)
        );
        assert_eq!(result.blocks[1].completion, BlockCompletion::Failed);
        assert_eq!(
            result.blocks[1].failure_message.as_deref(),
            Some("operation_deadline")
        );
        let can_retry = restored.borrow().can_retry(retry);
        assert!(can_retry);
        apply_screen_image_snapshot(&slot, &result, false, can_retry, Default::default()).unwrap();

        let rows = window.get_screen_blocks();
        assert_eq!(rows.row_data(0).unwrap().translation, MANUAL_TRANSLATION);
        assert!(rows.row_data(1).unwrap().failed);
        assert!(!window.get_screen_translating());
        assert!(window.get_screen_translation_retry_enabled());
    }

    #[test]
    fn screen_provider_unavailable_before_the_first_partial_is_saved() {
        let request_id = RequestId::new();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        recognized_request_with_sources(&coordinator, request_id, &["Close the window."]);

        assert!(
            finish_screen_translation_failure(
                &coordinator,
                request_id,
                Some(super::ScreenUnavailableProvider::Azure),
            )
            .is_some()
        );

        let mut snapshot = coordinator.borrow().finished_snapshot(request_id).unwrap();
        let direction = coordinator.borrow().language_direction(request_id);
        assert!(direction.is_none());
        assert!(
            snapshot
                .blocks
                .iter()
                .all(|block| block.copyable_translation().is_none())
        );
        assert!(super::should_save_failed_screen_result(&snapshot, false));

        snapshot.unavailable_provider = None;
        assert!(!super::should_save_failed_screen_result(&snapshot, false));
    }

    #[test]
    fn screen_provider_unavailable_notice_is_redacted_and_localized_after_reopen() {
        use crate::{
            screen_result_window::ScreenResultWindowSlot,
            screenshot_store::{ScreenshotRetention, ScreenshotStore},
            translator_status::ScreenUnavailableProvider,
        };
        use rust_protocol::{
            BlockCompletion, ScreenTranslationDirection, TranslatedScreenBlock,
            TranslationBackendCapabilities, TranslationFailureKind, TranslationFailureReport,
            TranslationLanguage,
        };

        let capture = RequestId::new();
        let direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        recognized_request_with_sources(
            &coordinator,
            capture,
            &["25 февраля 2025", "Close the window."],
        );
        coordinator
            .borrow_mut()
            .apply_partial(
                capture,
                0,
                ScreenBlockId::from("block-1"),
                "25 февраля 2025".into(),
                Some(direction),
            )
            .unwrap();

        let mut failure = TranslationFailureReport {
            kind: TranslationFailureKind::Unavailable,
            provider_id: Some("not-a-known-provider".into()),
            retry_after_ms: Some(1_234),
            required_catalog_id: None,
            detail: "foreign-response-for-redaction-test".into(),
            attempts: Vec::new(),
        };
        assert_eq!(ScreenUnavailableProvider::from_failure(&failure), None);
        failure.provider_id = Some("azure".into());
        let cause = ScreenUnavailableProvider::from_failure(&failure);
        assert_eq!(cause, Some(ScreenUnavailableProvider::Azure));
        assert!(finish_screen_translation_failure(&coordinator, capture, cause).is_some());
        let (snapshot, source, target) = coordinator.borrow().result_snapshot(capture).unwrap();
        assert_eq!(
            snapshot.blocks[0].copyable_translation(),
            Some("25 февраля 2025")
        );
        assert_eq!(snapshot.blocks[1].completion, BlockCompletion::Failed);

        let directory = tempfile::tempdir().unwrap();
        let store =
            ScreenshotStore::open(directory.path(), ScreenshotRetention::default()).unwrap();
        let saved = store
            .persist_snapshot(&snapshot, Some((source, target)))
            .unwrap()
            .unwrap();
        let archive = std::fs::read_to_string(saved).unwrap();
        assert!(archive.contains("\"unavailable_provider\":\"azure\""));
        assert!(!archive.contains(&failure.detail));
        assert!(!archive.contains("retry_after_ms"));
        drop(coordinator);

        let restored = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let reopened = restored
            .borrow_mut()
            .restore_archived_document(store.load_latest_result(1).unwrap().unwrap());
        assert_eq!(reopened, capture);
        let snapshot = restored.borrow().finished_snapshot(reopened).unwrap();

        i_slint_backend_testing::init_no_event_loop();
        let slot = ScreenResultWindowSlot::test_slot(reopened, 0);
        for (locale, expected) in [
            (UiLocale::English, "Microsoft Azure is unavailable."),
            (UiLocale::Russian, "Microsoft Azure сейчас недоступен."),
        ] {
            let notice = screen_result_provider_notice(&snapshot, false, || locale);
            apply_screen_image_snapshot(&slot, &snapshot, false, true, notice).unwrap();
            assert_eq!(slot.window.get_screen_translation_notice(), expected);
            assert!(slot.window.get_screen_translation_retry_enabled());
        }

        let (retry, _) = restored
            .borrow_mut()
            .begin_retry(reopened, snapshot.revision, 1)
            .unwrap();
        let (revision, input, _) = restored.borrow().translation_input(retry).unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].block_id, ScreenBlockId::from("block-2"));
        assert!(finish_screen_translation_failure(&restored, reopened, cause).is_none());
        let pending = restored.borrow().display_snapshot(retry).unwrap();
        let retry_slot = ScreenResultWindowSlot::test_slot(retry, 0);
        let notice = screen_result_provider_notice(&pending, true, || UiLocale::English);
        apply_screen_image_snapshot(&retry_slot, &pending, true, false, notice).unwrap();
        assert!(retry_slot.window.get_screen_translation_notice().is_empty());

        restored
            .borrow_mut()
            .apply_completed(
                retry,
                revision,
                vec![TranslatedScreenBlock {
                    block_id: input[0].block_id.clone(),
                    translated_text: "Закройте окно.".into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                }],
                source,
                target,
                TranslationBackendCapabilities::limited(),
            )
            .unwrap();
        let (terminal, _, _) = completed_screen_result_snapshot(&restored, retry).unwrap();
        assert!(finish_screen_translation_failure(&restored, retry, cause).is_none());
        let saved = store
            .persist_snapshot(&terminal, Some((source, target)))
            .unwrap()
            .unwrap();
        let archive = std::fs::read_to_string(saved).unwrap();
        assert!(!archive.contains("unavailable_provider"));
    }

    #[test]
    fn text_mode_selects_and_copies_the_visible_row_by_pointer_and_keyboard() {
        use crate::{RuntimeEvent, screen_result_window::ScreenResultWindowSlot};
        use i_slint_backend_testing::ElementHandle;
        use slint::{
            ComponentHandle, LogicalSize,
            platform::{Key, PointerEventButton, WindowEvent},
        };

        i_slint_backend_testing::init_no_event_loop();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let id = RequestId::new();
        recognized_request_with_sources(&coordinator, id, &["Alpha", "Beta"]);
        coordinator
            .borrow_mut()
            .apply_partial(id, 0, ScreenBlockId::from("block-1"), "Альфа".into(), None)
            .unwrap();
        let snapshot = coordinator.borrow().display_snapshot(id).unwrap();
        let slot = ScreenResultWindowSlot::test_slot(id, 0);
        let copied = Rc::new(RefCell::new(Vec::new()));
        let outgoing = Rc::clone(&copied);
        slot.wire_copy_action(move |event| {
            let RuntimeEvent::ScreenCopyTextRequested { text, .. } = event else {
                panic!("expected a copy request");
            };
            outgoing.borrow_mut().push(text);
        });
        let window = &*slot.window;
        apply_screen_image_snapshot(&slot, &snapshot, true, false, Default::default()).unwrap();
        window.set_screen_selected_block(0);
        window.set_screen_view_mode(0);
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(600., 400.));
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
        let find = |label: &str| {
            ElementHandle::find_by_accessible_label(window, label)
                .find(|element| element.accessible_checked().is_some())
                .unwrap_or_else(|| panic!("missing selectable text row {label}"))
        };
        let press = |key: Key| {
            let text = slint::SharedString::from(key);
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
        };
        let alpha = find("Альфа");
        let beta = find("Beta");
        beta.mock_single_click(PointerEventButton::Left);
        assert_eq!(window.get_screen_selected_block(), 1);
        assert_eq!(beta.accessible_checked(), Some(true));
        assert_eq!(alpha.accessible_checked(), Some(false));
        window.invoke_screen_copy_text_requested("selected".into());

        alpha.mock_single_click(PointerEventButton::Left);
        assert_eq!(alpha.accessible_checked(), Some(true));
        window.invoke_screen_copy_text_requested("selected".into());
        press(Key::Tab);
        press(Key::Return);
        assert_eq!(window.get_screen_selected_block(), 1);
        assert_eq!(beta.accessible_checked(), Some(true));
        window.invoke_screen_copy_text_requested("selected".into());
        assert_eq!(&*copied.borrow(), &["Beta", "Альфа", "Beta"]);
    }

    #[test]
    fn copy_uses_displayed_rows_until_queued_partial_refresh() {
        use crate::{
            RuntimeEvent,
            screen_result_window::{ScreenResultWindowRegistry, ScreenResultWindowSlot},
        };

        i_slint_backend_testing::init_no_event_loop();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let id = RequestId::new();
        recognized_request_with_sources(&coordinator, id, &["Alpha", "Beta"]);
        let slot = ScreenResultWindowSlot::test_slot(id, 0);
        let not_translated = slot.window.get_screen_untranslated_label();
        let mut windows = ScreenResultWindowRegistry::default();
        windows.insert(slot.clone());
        let events = Rc::new(RefCell::new(Vec::new()));
        let pending = Rc::clone(&events);
        slot.wire_copy_action(move |event| pending.borrow_mut().push(event));
        coordinator
            .borrow_mut()
            .apply_partial(id, 0, ScreenBlockId::from("block-1"), "Альфа".into(), None)
            .unwrap();
        let first = coordinator.borrow().display_snapshot(id).unwrap();
        apply_screen_image_snapshot(&slot, &first, true, true, Default::default()).unwrap();
        slot.window.set_screen_selected_block(1);
        coordinator
            .borrow_mut()
            .apply_partial(id, 0, ScreenBlockId::from("block-2"), "Бета".into(), None)
            .unwrap();
        assert!(coordinator.borrow_mut().queue_partial_refresh(id));

        let click = |mode: &str| slot.window.invoke_screen_copy_text_requested(mode.into());
        let delivered_texts = || {
            events
                .borrow_mut()
                .drain(..)
                .map(|event| match event {
                    RuntimeEvent::ScreenCopyTextRequested { owner, text, .. } => {
                        assert_eq!(owner.current_slot(&windows).unwrap().request_id(), id);
                        text
                    }
                    _ => panic!("unexpected event from the copy menu"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(slot.window.get_screen_copy_ready_blocks(), 1);
        for mode in ["selected", "translation", "original", "both"] {
            click(mode);
        }

        assert!(coordinator.borrow_mut().take_partial_refresh(id));
        let second = coordinator.borrow().display_snapshot(id).unwrap();
        apply_screen_image_snapshot(&slot, &second, true, true, Default::default()).unwrap();
        assert_eq!(slot.window.get_screen_copy_ready_blocks(), 2);
        assert_eq!(
            delivered_texts(),
            [
                "Beta".to_owned(),
                "Альфа".to_owned(),
                "Alpha\n\nBeta".to_owned(),
                format!("Alpha\nАльфа\n\nBeta\n{not_translated}"),
            ]
        );
        for mode in ["selected", "translation", "original", "both"] {
            click(mode);
        }
        assert_eq!(
            delivered_texts(),
            [
                "Бета",
                "Альфа\n\nБета",
                "Alpha\n\nBeta",
                "Alpha\nАльфа\n\nBeta\nБета",
            ]
        );
        click("selected");
        let RuntimeEvent::ScreenCopyTextRequested { owner, .. } =
            events.borrow_mut().pop().unwrap()
        else {
            panic!("expected a copy request");
        };
        windows.retire(id, "test");
        windows.insert(ScreenResultWindowSlot::test_slot(id, 0));
        assert!(owner.current_slot(&windows).is_none());
    }

    #[test]
    fn screen_copy_worker_receipts_preserve_retry_and_window_ownership() {
        use std::{io, io::Write, sync::mpsc, time::Duration};

        #[cfg(debug_assertions)]
        use i_slint_backend_testing::ElementHandle;
        use rust_protocol::{InputHostCommand, SpeechOutputMode};
        use slint::{ComponentHandle, LogicalSize};

        use crate::{
            AppState, JsonWriter, PendingScreenCopy, RuntimeEvent, SavedSettings, SpeechBackend,
            finish_screen_copy,
            screen_result_window::{ScreenResultWindowRegistry, ScreenResultWindowSlot},
            submit_screen_copy,
        };

        struct CommandSink {
            bytes: Vec<u8>,
            received: mpsc::Sender<InputHostCommand>,
        }

        impl Write for CommandSink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.bytes.is_empty() {
                    return Ok(());
                }
                let line = std::mem::take(&mut self.bytes);
                let command = serde_json::from_slice(
                    line.strip_suffix(b"\n").ok_or(io::ErrorKind::InvalidData)?,
                )?;
                self.received
                    .send(command)
                    .map_err(|_| io::ErrorKind::BrokenPipe.into())
            }
        }

        i_slint_backend_testing::init_no_event_loop();
        let id = RequestId::new();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        recognized_request_with_sources(&coordinator, id, &["Alpha", "Beta", "Gamma", "Delta"]);
        coordinator
            .borrow_mut()
            .apply_partial(id, 0, ScreenBlockId::from("block-1"), "Альфа".into(), None)
            .unwrap();
        let snapshot = coordinator.borrow().display_snapshot(id).unwrap();
        let windows = RefCell::new(ScreenResultWindowRegistry::default());
        let state = RefCell::new(AppState::new(
            "whisper-large-v3-turbo".into(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        ));
        let (received, commands) = mpsc::channel();
        let input = JsonWriter::start(
            CommandSink {
                bytes: Vec::new(),
                received,
            },
            "screen-copy-test",
        )
        .unwrap();
        let events = Rc::new(RefCell::new(Vec::new()));
        let open_window = || {
            let slot = ScreenResultWindowSlot::test_slot(id, 0);
            slint::select_bundled_translation("en").unwrap();
            let events = Rc::clone(&events);
            slot.wire_copy_action(move |event| events.borrow_mut().push(event));
            apply_screen_image_snapshot(&slot, &snapshot, true, false, Default::default()).unwrap();
            slot.window.show().unwrap();
            slot.window.window().set_size(LogicalSize::new(600., 400.));
            windows.borrow_mut().insert(slot.clone());
            slot
        };
        let copy = |slot: &ScreenResultWindowSlot, choice: &str| {
            slot.window.invoke_screen_copy_text_requested(choice.into());
            let RuntimeEvent::ScreenCopyTextRequested { owner, mode, text } = events
                .borrow_mut()
                .pop()
                .expect("copy callback must submit an action")
            else {
                panic!("expected a screen copy action");
            };
            submit_screen_copy(
                PendingScreenCopy { owner, mode, text },
                &windows,
                &state,
                &input,
            )
            .unwrap();
        };
        let command = |expected: &str| {
            let InputHostCommand::CopyText { request_id, text } =
                commands.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected CopyText on the worker stream");
            };
            assert_eq!(text, expected);
            request_id
        };
        let finish = |request, copied| finish_screen_copy(request, copied, &windows, &state);
        let assert_status =
            |slot: &ScreenResultWindowSlot, pending: bool, failed: bool, copied: bool| {
                let window = &*slot.window;
                i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
                assert_eq!(window.get_screen_copy_pending(), pending);
                assert_eq!(window.get_screen_copy_failed(), failed);
                assert_eq!(window.get_screen_copied(), copied);
                #[cfg(debug_assertions)]
                {
                    let label = if failed {
                        "Copy failed"
                    } else if copied {
                        "COPIED"
                    } else {
                        "COPY TEXT"
                    };
                    let menu = ElementHandle::find_by_accessible_label(window, label)
                        .next()
                        .unwrap_or_else(|| panic!("missing copy menu label: {label}"));
                    assert_eq!(menu.accessible_enabled(), Some(!pending));
                }
            };

        let original = open_window();
        assert_status(&original, false, false, false);
        copy(&original, "translation");
        let first = command("Альфа");
        assert_status(&original, true, false, false);
        copy(&original, "original");
        assert_eq!(state.borrow().screen_copy_requests.len(), 1);

        finish(first, false);
        assert_status(&original, false, true, false);
        assert!(state.borrow().screen_copy_requests.is_empty());
        copy(&original, "translation");
        let retry = command("Альфа");
        assert_ne!(retry, first);
        finish(first, true);
        assert_status(&original, true, false, false);
        assert!(state.borrow().screen_copy_requests.contains_key(&retry));

        windows.borrow_mut().retire(id, "closed for copy test");
        let reopened = open_window();
        assert_status(&reopened, false, false, false);
        copy(&reopened, "translation");
        let current = command("Альфа");
        assert_ne!(current, retry);
        finish(retry, true);
        assert_status(&reopened, true, false, false);
        assert_eq!(state.borrow().screen_copy_requests.len(), 1);
        assert!(state.borrow().screen_copy_requests.contains_key(&current));

        finish(current, true);
        assert_status(&reopened, false, false, true);
        assert!(state.borrow().screen_copy_requests.is_empty());
        finish(current, false);
        assert_status(&reopened, false, false, true);

        // An unchanged display refresh does not alter the acknowledged payload.
        apply_screen_image_snapshot(&reopened, &snapshot, true, false, Default::default()).unwrap();
        assert_status(&reopened, false, false, true);
        let advance = |number, text: &str| {
            coordinator
                .borrow_mut()
                .apply_partial(
                    id,
                    0,
                    ScreenBlockId::from(format!("block-{number}")),
                    text.into(),
                    None,
                )
                .unwrap();
            let next = coordinator.borrow().display_snapshot(id).unwrap();
            apply_screen_image_snapshot(&reopened, &next, true, false, Default::default()).unwrap();
            assert_eq!(reopened.window.get_screen_copy_ready_blocks(), number);
        };
        advance(2, "Бета");
        assert_status(&reopened, false, false, false);

        let change_locale = |locale| {
            slint::select_bundled_translation(locale).unwrap();
            i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
        };
        copy(&reopened, "original");
        finish(command("Alpha\n\nBeta\n\nGamma\n\nDelta"), true);
        change_locale("ru");
        assert_eq!(
            reopened.window.get_screen_untranslated_label(),
            "Не переведено"
        );
        assert!(
            reopened.window.get_screen_copied(),
            "the original text did not change"
        );
        change_locale("en");

        copy(&reopened, "both");
        finish(
            command("Alpha\nАльфа\n\nBeta\nБета\n\nGamma\nNot translated\n\nDelta\nNot translated"),
            true,
        );
        assert_status(&reopened, false, false, true);
        change_locale("ru");
        assert_eq!(
            reopened.window.get_screen_untranslated_label(),
            "Не переведено"
        );
        assert!(
            !reopened.window.get_screen_copied(),
            "the localized clipboard text changed"
        );
        copy(&reopened, "both");
        finish(
            command("Alpha\nАльфа\n\nBeta\nБета\n\nGamma\nНе переведено\n\nDelta\nНе переведено"),
            true,
        );
        assert!(reopened.window.get_screen_copied());
        change_locale("en");
        assert_status(&reopened, false, false, false);

        copy(&reopened, "translation");
        let outdated = command("Альфа\n\nБета");
        advance(3, "Гамма");
        assert_status(&reopened, true, false, false);
        finish(outdated, true);
        assert_status(&reopened, false, false, false);

        copy(&reopened, "original");
        let original_text = command("Alpha\n\nBeta\n\nGamma\n\nDelta");
        advance(4, "Дельта");
        finish(original_text, true);
        assert_status(&reopened, false, false, true);

        let select = |index| {
            reopened.window.set_screen_selected_block(index);
            reopened.window.invoke_screen_block_selected(index);
        };
        select(0);
        assert_status(&reopened, false, false, true);
        copy(&reopened, "selected");
        finish(command("Альфа"), true);
        assert_status(&reopened, false, false, true);
        select(1);
        assert_status(&reopened, false, false, false);
        copy(&reopened, "selected");
        let earlier_selection = command("Бета");
        select(2);
        finish(earlier_selection, true);
        assert_status(&reopened, false, false, false);
    }

    #[test]
    fn partial_image_is_busy_without_failure_markers_until_terminal_completion() {
        use rust_protocol::{
            BlockCompletion, TranslatedScreenBlock, TranslationBackendCapabilities,
            TranslationLanguage,
        };
        use slint::Model;

        i_slint_backend_testing::init_no_event_loop();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let request_id = RequestId::new();
        recognized_request_with_sources(
            &coordinator,
            request_id,
            &["Recognized screen text", "Still translating"],
        );
        coordinator
            .borrow_mut()
            .apply_partial(
                request_id,
                0,
                ScreenBlockId::from("block-1"),
                "Перевод".into(),
                None,
            )
            .unwrap();
        let snapshot = coordinator
            .borrow()
            .partial_result_snapshot(request_id)
            .unwrap();
        let slot = crate::screen_result_window::ScreenResultWindowSlot::test_slot(request_id, 0);
        let window = &slot.window;

        apply_screen_image_snapshot(&slot, &snapshot, true, true, Default::default()).unwrap();
        assert!(window.get_screen_translating());
        assert!(!window.get_screen_translation_retry_enabled());
        assert_eq!(window.get_screen_notice_height(), 52.0);
        assert_eq!(window.get_screen_failed_blocks(), 0);
        assert_eq!(window.get_screen_crop_image().size().width, 1);
        assert_eq!(
            window.get_screen_blocks().row_data(0).unwrap().translation,
            "Перевод"
        );
        assert!(!window.get_screen_blocks().row_data(1).unwrap().failed);
        assert!(
            !window
                .get_screen_blocks()
                .row_data(1)
                .unwrap()
                .not_placeable
        );
        assert!(coordinator.borrow().is_active_work_request(request_id));

        coordinator
            .borrow_mut()
            .apply_completed(
                request_id,
                0,
                vec![
                    TranslatedScreenBlock {
                        block_id: ScreenBlockId::from("block-1"),
                        translated_text: "Перевод".into(),
                        completion: BlockCompletion::Completed,
                        failure_message: None,
                    },
                    TranslatedScreenBlock {
                        block_id: ScreenBlockId::from("block-2"),
                        translated_text: "".into(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some("timeout".into()),
                    },
                ],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        coordinator.borrow_mut().complete(request_id);
        let (snapshot, source, target) = coordinator.borrow().result_snapshot(request_id).unwrap();
        assert_eq!(
            (source, target),
            (TranslationLanguage::English, TranslationLanguage::Russian)
        );
        let can_retry = coordinator.borrow().can_retry(request_id);
        assert!(can_retry, "partial terminal failure retains retry metadata");
        apply_screen_image_snapshot(&slot, &snapshot, false, can_retry, Default::default())
            .unwrap();
        assert!(!window.get_screen_translating());
        assert!(window.get_screen_translation_retry_enabled());
        assert_eq!(window.get_screen_failed_blocks(), 1);
        assert!(window.get_screen_blocks().row_data(1).unwrap().failed);
    }

    #[test]
    fn completed_screen_result_can_retire_another_terminal_compact_without_borrow_panic() {
        use rust_protocol::{
            BlockCompletion, TranslatedScreenBlock, TranslationBackendCapabilities,
            TranslationLanguage,
        };

        i_slint_backend_testing::init_no_event_loop();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let screen_b = RequestId::new();
        recognized_request(&coordinator, screen_b);
        coordinator
            .borrow_mut()
            .apply_completed(
                screen_b,
                0,
                vec![TranslatedScreenBlock {
                    block_id: ScreenBlockId::from("block-1"),
                    translated_text: "Переведённый текст".into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                }],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        let ordinary_a = RequestId::new();
        let current = TranslationPreviewSlot {
            preview: Rc::new(TranslationPreview::new().unwrap()),
            presenter: attached_presenter(51),
            attached: Rc::new(Cell::new(false)),
        };
        let previews = Rc::new(RefCell::new(TranslationPreviewRegistry {
            current: current.clone(),
            current_request: Some(ordinary_a),
            detached: Vec::new(),
            blur_radius: 0,
        }));

        let (snapshot, _, _) = completed_screen_result_snapshot(&coordinator, screen_b).unwrap();
        assert!(
            take_terminal_compact_for_screen_result(&previews, screen_b, None, |_| false).is_none(),
            "a delayed result must keep a compact preview shown by a different request"
        );
        let retired = take_terminal_compact_for_screen_result(
            &previews,
            screen_b,
            Some(ordinary_a),
            |request| coordinator.borrow().is_active_work_request(request),
        )
        .unwrap();
        retire_translation_preview(&retired, "screen_result_ready");
        close_screen_translation_request(&coordinator, ordinary_a, |_| {});

        assert_eq!(snapshot.request_id, screen_b);
        assert_eq!(snapshot.blocks[0].translation, "Переведённый текст");
        assert_eq!(previews.borrow().current_request, None);
        assert!(!current.presenter.has_active_presentation());
        assert!(coordinator.borrow().result_snapshot(screen_b).is_ok());
    }

    #[test]
    fn stale_screen_failure_does_not_complete_a_newer_request() {
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let stale_request = RequestId::new();
        recognized_request(&coordinator, stale_request);
        let current_request = RequestId::new();
        let anchor = recognized_request(&coordinator, current_request);

        assert_eq!(
            finish_screen_translation_failure(&coordinator, stale_request, None),
            None
        );
        assert!(coordinator.borrow().has_active_work());
        assert_eq!(coordinator.borrow().anchor(current_request), Some(anchor));
    }

    #[test]
    fn worker_screen_cancellation_preserves_partial_translation_for_retry() {
        use rust_protocol::{ScreenTranslationDirection, TranslationLanguage};

        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let original = RequestId::new();
        let anchor = recognized_request_with_sources(&coordinator, original, &["Alpha", "Bravo"]);
        coordinator
            .borrow_mut()
            .apply_partial(
                original,
                0,
                "block-1".into(),
                "Альфа".into(),
                Some(ScreenTranslationDirection {
                    source_language: TranslationLanguage::English,
                    target_language: TranslationLanguage::Russian,
                }),
            )
            .unwrap();

        assert_eq!(
            finish_cancelled_screen_translation(&coordinator, original),
            Some(anchor)
        );
        let snapshot = coordinator.borrow().finished_snapshot(original).unwrap();
        assert_eq!(snapshot.blocks[0].copyable_translation(), Some("Альфа"));
        assert!(coordinator.borrow().can_retry(original));
        let (retry, _) = coordinator
            .borrow_mut()
            .begin_retry(original, snapshot.revision, 1)
            .unwrap();
        let (_, retry_input, _) = coordinator.borrow().translation_input(retry).unwrap();
        assert_eq!(retry_input.len(), 1);
        assert_eq!(retry_input[0].block_id.as_str(), "block-2");

        let replacement = RequestId::new();
        recognized_request(&coordinator, replacement);
        assert_eq!(
            finish_cancelled_screen_translation(&coordinator, retry),
            None
        );
        assert!(coordinator.borrow().is_active_work_request(replacement));

        close_screen_translation_request(&coordinator, replacement, |_| {});
        assert_eq!(
            finish_cancelled_screen_translation(&coordinator, replacement),
            None
        );
    }

    #[test]
    fn dismissing_ocr_progress_releases_the_borrow_before_cancellation_cleanup() {
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let request_id = RequestId::new();
        let anchor = PhysicalRect {
            x: 1909,
            y: 611,
            width: 1,
            height: 1,
        };
        coordinator.borrow_mut().begin(request_id);
        assert!(coordinator.borrow_mut().selected(request_id, anchor));
        let mut cancelled = false;

        close_screen_translation_request(&coordinator, request_id, |cancellation| {
            assert_eq!(cancellation, ScreenTranslationCancellation::Ocr(request_id));
            coordinator.borrow_mut().discard_pending(request_id);
            cancelled = true;
        });

        assert!(cancelled);
        assert!(!coordinator.borrow().has_active_work());
        let next_request = RequestId::new();
        recognized_request(&coordinator, next_request);
        assert_eq!(coordinator.borrow().anchor(next_request), Some(anchor));
    }

    fn pending_translation() -> PendingTranslation {
        PendingTranslation {
            origin: TranslationOrigin::Translator,
            source_text: "Retain the failed request".to_owned(),
            source_language: None,
            target_language: None,
            language_policy: TranslationLanguagePolicy::default(),
            started: Instant::now(),
            request_started_unix_ms: 1,
            first_partial_shown: false,
            stable_paragraphs: None,
        }
    }

    #[test]
    fn failed_cloak_releases_registry_and_empty_id_presenter_is_retired_before_reuse() {
        i_slint_backend_testing::init_no_event_loop();
        let stale = RequestId::new();
        let next = RequestId::new();
        let current = TranslationPreviewSlot {
            preview: Rc::new(TranslationPreview::new().unwrap()),
            presenter: presented_presenter(42),
            attached: Rc::new(Cell::new(false)),
        };
        let pinned = TranslationPreviewSlot {
            preview: Rc::new(TranslationPreview::new().unwrap()),
            presenter: attached_presenter(43),
            attached: Rc::new(Cell::new(false)),
        };
        pinned.preview.set_pinned(true);
        let registry = Rc::new(RefCell::new(TranslationPreviewRegistry {
            current: current.clone(),
            current_request: Some(stale),
            detached: vec![pinned.clone()],
            blur_radius: 0,
        }));

        assert!(cloak_compact_previews_owned(&registry).is_err());
        assert!(registry.try_borrow_mut().is_ok());
        current.preview.set_request_id("".into());
        let retired =
            take_terminal_compact_for_screen_result(&registry, next, Some(stale), |_| false)
                .expect("terminal unpinned preview must be retired even with empty request id");
        retire_translation_preview(&retired, "test_result_ready");
        assert!(!current.presenter.has_active_presentation());
        assert_eq!(registry.borrow().detached.len(), 1);
        assert!(pinned.preview.get_pinned());

        registry.borrow_mut().reserve_current(next);
        prepare_without_native(&current.presenter);
        show_translation_preview_at(next, None, "", "retry result", None, &registry, true);
        assert_eq!(current.preview.get_request_id().as_str(), next.to_string());
        assert!(!current.presenter.has_active_presentation());
        prepare_without_native(&current.presenter);
    }

    #[test]
    fn failed_screen_document_is_released_when_its_unpinned_compact_is_superseded() {
        i_slint_backend_testing::init_no_event_loop();
        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let failed = RequestId::new();
        recognized_request(&coordinator, failed);
        assert!(finish_screen_translation_failure(&coordinator, failed, None).is_some());
        let current = TranslationPreviewSlot {
            preview: Rc::new(TranslationPreview::new().unwrap()),
            presenter: attached_presenter(45),
            attached: Rc::new(Cell::new(false)),
        };
        let previews = Rc::new(RefCell::new(TranslationPreviewRegistry {
            current: current.clone(),
            current_request: Some(failed),
            detached: Vec::new(),
            blur_radius: 0,
        }));
        let next = RequestId::new();
        assert!(matches!(
            coordinator.borrow_mut().begin(next),
            ScreenTranslationBegin::Started(_)
        ));
        assert!(coordinator.borrow().source_text(failed).is_some());
        let retired = take_superseded_screen_compact(&previews, &coordinator, Some(failed), next);
        assert!(retired.is_some());
        assert!(coordinator.borrow().source_text(failed).is_none());
        assert_eq!(previews.borrow().current_request, None);
        assert!(coordinator.borrow().is_selecting(next));

        coordinator.borrow_mut().close(next);
        let pinned = RequestId::new();
        recognized_request(&coordinator, pinned);
        assert!(finish_screen_translation_failure(&coordinator, pinned, None).is_some());
        previews.borrow_mut().current_request = Some(pinned);
        current.preview.set_pinned(true);
        let later = RequestId::new();
        assert!(matches!(
            coordinator.borrow_mut().begin(later),
            ScreenTranslationBegin::Started(_)
        ));
        assert!(
            take_superseded_screen_compact(&previews, &coordinator, Some(pinned), later).is_none()
        );
        assert!(coordinator.borrow().source_text(pinned).is_some());
    }

    #[test]
    fn saving_a_translation_draft_leaves_the_ocr_source_intact() {
        use rust_protocol::{
            BlockCompletion, TranslatedScreenBlock, TranslationBackendCapabilities,
            TranslationLanguage,
        };

        let coordinator = Rc::new(RefCell::new(ScreenTranslationCoordinator::default()));
        let request_id = RequestId::new();
        recognized_request(&coordinator, request_id);
        coordinator
            .borrow_mut()
            .apply_completed(
                request_id,
                0,
                vec![TranslatedScreenBlock {
                    block_id: ScreenBlockId::from("block-1"),
                    translated_text: "Бросает молнию и наносит урон".into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                }],
                TranslationLanguage::English,
                TranslationLanguage::Russian,
                TranslationBackendCapabilities::structured(),
            )
            .unwrap();
        let before = coordinator.borrow().result_snapshot(request_id).unwrap().0;
        let id = ScreenBlockId::from("block-1");
        let revision = save_screen_translation_edit(
            &coordinator,
            request_id,
            &id,
            before.revision,
            "Исправленная строка".into(),
        )
        .unwrap();
        let after = coordinator.borrow().result_snapshot(request_id).unwrap().0;
        assert!(revision > before.revision);
        assert_eq!(after.blocks[0].translation, "Исправленная строка");
        assert_eq!(after.blocks[0].source, before.blocks[0].source);
    }

    #[test]
    fn ordinary_failure_keeps_pending_origin_when_no_install_is_offered() {
        let mut pending = Some(pending_translation());
        assert!(take_pending_translation_install_offer(None, &mut pending).is_none());
        let retained = pending.expect("ordinary failure must retain its delivery origin");
        assert!(matches!(retained.origin, TranslationOrigin::Translator));
        assert_eq!(retained.source_text, "Retain the failed request");
    }

    #[test]
    fn offered_install_takes_the_pending_request_once() {
        let mut pending = Some(pending_translation());
        let offer = CompactInstallOffer {
            catalog_id: "compact-test".to_owned(),
            display_name: "Compact test".to_owned(),
            size_bytes: 7,
        };
        let (actual, transferred) =
            take_pending_translation_install_offer(Some(offer.clone()), &mut pending).unwrap();
        assert_eq!(actual, offer);
        assert!(pending.is_none());
        assert_eq!(transferred.source_text, "Retain the failed request");
        assert!(take_pending_translation_install_offer(Some(offer), &mut pending).is_none());
    }
}

#[cfg(test)]
mod product_icon_tests {
    #[test]
    fn tray_waveform_is_the_accent_without_a_graphite_stripe() {
        let source = include_str!("../assets/tray-icon.svg");
        assert_eq!(source.matches("fill=\"#ef5048\"").count(), 5);
        assert!(
            !source.contains("stroke=\"#111317\"") && !source.contains("fill=\"#111317\""),
            "the tiny tray mark must not paint graphite over the red waveform",
        );
    }
}

#[cfg(test)]
mod screen_translation_privacy_tests {
    use rust_protocol::{RequestId, TranslationLanguage, TranslationResult};

    use super::record_translation_history;

    fn result(source: &str) -> TranslationResult {
        TranslationResult {
            request_id: RequestId::new(),
            source_text: source.to_owned(),
            translated_text: "translated".to_owned(),
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
            tier: None,
            provider: None,
            attempts: Vec::new(),
            processing_duration_ms: 1,
            first_token_duration_ms: 1,
            backend_request_count: 1,
            tokenize_duration_ms: 0,
            chunk_count: 1,
            protected_values_changed: false,
        }
    }

    #[test]
    fn recognized_screen_text_never_enters_history_when_history_is_disabled() {
        let canary = "SECRET_SCREEN_OCR_CANARY";
        let mut history = Vec::new();
        record_translation_history(&mut history, false, &result(canary), 7);
        assert!(history.is_empty());

        record_translation_history(&mut history, true, &result(canary), 8);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].result.source_text, canary);
    }

    #[test]
    fn screen_translation_dispatch_is_independent_of_the_selection_shortcut() {
        let translation = include_str!("main.rs")
            .split_once("fn begin_screen_translation(")
            .expect("screen translation dispatcher exists")
            .1
            .split_once("fn handle_input_event(")
            .expect("input handler follows screen translation dispatcher")
            .0;

        for selection_setting in ["translation_enabled", "HotkeyAction::Translate"] {
            assert!(
                !translation.contains(selection_setting),
                "screen translation must not depend on the selected-text shortcut: {selection_setting}"
            );
        }
        for route_check in [
            "state.translation_path_can_start()",
            "state.translation_waits_for_local()",
            "UiText::ChooseTranslationRoute",
            "TranslationWorkerCommand::TranslateBlocks",
        ] {
            assert!(
                translation.contains(route_check),
                "screen translation must retain its provider route: {route_check}"
            );
        }
    }

    #[test]
    fn screen_translation_route_has_no_implicit_clipboard_or_temp_file_sink() {
        let source = include_str!("main.rs");
        let dispatch = source
            .split_once("fn dispatch_screen_capture_to_ocr(")
            .expect("screen capture dispatcher exists")
            .1
            .split_once("fn handle_ocr_event(")
            .expect("OCR event handler follows dispatcher")
            .0;
        let translation = source
            .split_once("fn begin_screen_translation(")
            .expect("screen translation dispatcher exists")
            .1
            .split_once("fn handle_input_event(")
            .expect("input handler follows screen translation dispatcher")
            .0;

        assert_eq!(dispatch.matches(".send_ocr_capture(").count(), 1);
        assert_eq!(translation.matches("translation.send(&command)").count(), 1);
        for forbidden in ["CopyText", "std::fs", "tempfile", "File::create"] {
            assert!(
                !dispatch.contains(forbidden),
                "unexpected sink: {forbidden}"
            );
            assert!(
                !translation.contains(forbidden),
                "unexpected sink: {forbidden}"
            );
        }
    }
}

#[cfg(all(test, feature = "screen-translation"))]
mod screen_translation_outcome_tests {
    use rust_platform_windows::screen_capture::CaptureError;

    use super::{ScreenTranslationOutcome, ocr_deadline, screen_outcome_for_capture_error};

    #[test]
    fn a_larger_capture_gets_more_time_for_recognition() {
        let seconds = |width, height| {
            ocr_deadline(rust_protocol::PhysicalRect {
                x: 0,
                y: 0,
                width,
                height,
            })
            .as_secs()
        };
        assert_eq!(seconds(689, 886), 36);
        assert_eq!(seconds(3840, 2160), 112);
        assert_eq!(seconds(u32::MAX, u32::MAX), 180);
    }

    #[test]
    fn protected_and_empty_capture_failures_keep_their_user_facing_meaning() {
        assert_eq!(
            screen_outcome_for_capture_error(&CaptureError::ProtectedContent),
            ScreenTranslationOutcome::ProtectedContent
        );
        assert_eq!(
            screen_outcome_for_capture_error(&CaptureError::SecureDesktop),
            ScreenTranslationOutcome::ProtectedContent
        );
        assert_eq!(
            screen_outcome_for_capture_error(&CaptureError::EmptyRegion),
            ScreenTranslationOutcome::EmptySelection
        );
        assert_eq!(
            screen_outcome_for_capture_error(&CaptureError::NoOutputs),
            ScreenTranslationOutcome::CaptureUnavailable
        );
        let capture_limit = rust_platform_windows::screen_capture::MAX_CAPTURE_BYTES;
        assert_eq!(
            screen_outcome_for_capture_error(&CaptureError::AllocationTooLarge {
                requested: capture_limit as u64 + 1,
                limit: capture_limit,
            }),
            ScreenTranslationOutcome::CaptureUnavailable
        );
    }
}

#[cfg(test)]
mod worker_exit_isolation_tests {
    use std::time::Instant;

    use rust_protocol::{
        PhysicalRect, RequestId, SpeechOutputMode, TranslationLanguage, TranslationLanguagePolicy,
    };

    use super::{
        AppState, PendingTranslation, SavedSettings, SpeechBackend, TranslationOrigin, WorkerKind,
        supersede_translator_requests, worker_exit_affects_dictation,
    };

    fn pending(origin: TranslationOrigin) -> PendingTranslation {
        PendingTranslation {
            origin,
            source_text: "Hallo".to_owned(),
            source_language: None,
            target_language: None,
            language_policy: TranslationLanguagePolicy {
                primary: TranslationLanguage::English,
                secondary: TranslationLanguage::Russian,
            },
            started: Instant::now(),
            request_started_unix_ms: 0,
            first_partial_shown: false,
            stable_paragraphs: None,
        }
    }

    #[test]
    fn only_the_input_host_and_the_speech_worker_end_a_dictation() {
        assert!(worker_exit_affects_dictation(WorkerKind::Input));
        assert!(worker_exit_affects_dictation(WorkerKind::Speech));
        assert!(!worker_exit_affects_dictation(WorkerKind::Translation));
        #[cfg(feature = "screen-translation")]
        assert!(!worker_exit_affects_dictation(WorkerKind::Ocr));
    }

    #[test]
    fn a_new_translator_request_supersedes_only_older_translator_requests() {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        let older = RequestId::new();
        let screen = RequestId::new();
        state
            .pending_translations
            .insert(older, pending(TranslationOrigin::Translator));
        state.pending_translations.insert(
            screen,
            pending(TranslationOrigin::ScreenRegion {
                anchor: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
            }),
        );

        let superseded = supersede_translator_requests(&mut state);

        assert_eq!(superseded, vec![older]);
        // The replaced request's late cancel finds nothing to reset.
        assert!(!state.pending_translations.contains_key(&older));
        assert!(state.pending_translations.contains_key(&screen));
    }
}

#[cfg(test)]
mod history_clear_tests {
    use super::{HistoryClear, HistoryOwner};

    #[test]
    fn cleared_is_reported_only_after_both_workers_answer() {
        let mut progress = HistoryClear::default();
        assert_eq!(progress.outcome(), None);

        progress.answer(HistoryOwner::Speech, None);
        assert_eq!(progress.outcome(), None, "translation has not answered");

        progress.answer(HistoryOwner::Translation, None);
        assert_eq!(progress.outcome(), Some(Ok(())));
    }

    #[test]
    fn one_failed_worker_makes_the_whole_clear_a_failure() {
        let mut progress = HistoryClear::default();
        progress.answer(HistoryOwner::Translation, None);
        progress.answer(
            HistoryOwner::Speech,
            Some("history.json is in use by another process".to_owned()),
        );

        assert_eq!(
            progress.outcome(),
            Some(Err("history.json is in use by another process".to_owned()))
        );
    }

    #[test]
    fn a_late_second_answer_does_not_overwrite_the_first() {
        let mut progress = HistoryClear::default();
        progress.answer(HistoryOwner::Speech, Some("in use".to_owned()));
        progress.answer(HistoryOwner::Speech, None);
        assert!(!progress.is_waiting_for(HistoryOwner::Speech));
        assert!(progress.is_waiting_for(HistoryOwner::Translation));
        progress.answer(HistoryOwner::Translation, None);

        assert_eq!(progress.outcome(), Some(Err("in use".to_owned())));
    }
}

#[cfg(test)]
mod local_translation_model_state_tests {
    use rust_protocol::SpeechOutputMode;

    use super::{AppState, SavedSettings, SpeechBackend, apply_local_translation_model_state};

    fn state(keep_warm: bool) -> AppState {
        let mut state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &SavedSettings::default(),
        );
        state.translation_keep_warm = keep_warm;
        state.translation_worker_ready = true;
        state
    }

    #[test]
    fn a_per_request_release_shows_the_model_as_unloaded_but_ready() {
        let mut app = state(false);
        apply_local_translation_model_state(&mut app, Some("qwen35-9b-q4".to_owned()), true);
        assert_eq!(
            app.translation_loaded_model_id.as_deref(),
            Some("qwen35-9b-q4")
        );

        apply_local_translation_model_state(&mut app, Some("qwen35-9b-q4".to_owned()), false);

        assert_eq!(
            app.translation_loaded_model_id, None,
            "Resources must not say loaded"
        );
        assert_eq!(app.translation_ready, app.local_translation_enabled());
    }

    #[test]
    fn with_keep_warm_on_an_unloaded_model_is_not_ready() {
        let mut app = state(true);
        apply_local_translation_model_state(&mut app, Some("qwen35-9b-q4".to_owned()), false);

        assert_eq!(app.translation_loaded_model_id, None);
        assert!(!app.translation_ready);
    }

    #[test]
    fn recovered_local_model_waits_for_explicit_preparation_even_without_keep_warm() {
        let mut app = state(false);
        app.translation_ready = false;
        app.translation_prepare_deferred = true;
        app.translation_reload_on_next_use = true;

        apply_local_translation_model_state(&mut app, None, false);

        assert!(app.translation_waits_for_local());
        assert!(!app.translation_path_can_start());
        assert!(app.translation_reload_on_next_use);
        assert_eq!(
            app.translation_model_wait_budget(),
            std::time::Duration::from_secs(300)
        );

        apply_local_translation_model_state(&mut app, Some("qwen35-9b-q4".to_owned()), true);

        assert!(app.translation_path_can_start());
        assert!(!app.translation_prepare_deferred);
        assert!(!app.translation_reload_on_next_use);
        assert_eq!(
            app.translation_model_wait_budget(),
            super::TRANSLATION_DEADLINE
        );
    }

    #[test]
    fn a_pivot_only_update_changes_residency_without_acknowledging_direct_unload() {
        let mut app = state(true);
        app.translation_reload_on_next_use = true;
        app.translation_unloading = true;

        super::apply_translation_residency(&mut app, None, false, false, Some(true));

        assert!(app.translation_resources_loaded());
        assert!(app.translation_unloading);
        assert!(!app.translation_ready);
        assert!(app.translation_reload_on_next_use);

        super::apply_translation_residency(&mut app, None, false, false, Some(false));
        assert!(!app.translation_resources_loaded());
        assert!(app.translation_unloading);

        super::apply_translation_residency(&mut app, None, false, false, None);
        assert!(!app.translation_unloading);
        assert!(app.translation_path_can_start());
    }

    #[test]
    fn an_idle_release_keeps_the_selected_model_available_on_demand() {
        let mut app = state(true);
        let catalog_id = Some("qwen35-9b-q4".to_owned());
        app.selected_translation_model_id = catalog_id.clone();
        apply_local_translation_model_state(&mut app, catalog_id.clone(), true);

        super::apply_idle_translation_release(&mut app, catalog_id.clone());

        assert_eq!(app.translation_loaded_model_id, None);
        assert!(!app.translation_ready);
        assert!(app.translation_reload_on_next_use);
        assert!(app.translation_path_can_start());

        apply_local_translation_model_state(&mut app, catalog_id, true);
        assert!(app.translation_ready);
        assert!(!app.translation_reload_on_next_use);
    }

    #[test]
    fn an_idle_release_for_the_previous_model_does_not_change_the_replacement_route() {
        let mut app = state(true);
        let previous = Some("qwen35-9b-q4".to_owned());
        let replacement = Some("qwen35-4b-q4".to_owned());
        app.selected_translation_model_id = replacement.clone();
        app.translation_loaded_model_id = previous.clone();

        super::apply_idle_translation_release(&mut app, previous.clone());

        assert_eq!(app.translation_loaded_model_id, None);
        assert!(!app.translation_reload_on_next_use);
        assert!(!app.translation_path_can_start());

        apply_local_translation_model_state(&mut app, replacement.clone(), true);
        super::apply_idle_translation_release(&mut app, previous);

        assert_eq!(app.translation_loaded_model_id, replacement);
        assert!(app.translation_ready);
        assert!(!app.translation_reload_on_next_use);
    }

    #[test]
    fn an_idle_release_during_model_selection_does_not_reload_the_previous_model() {
        let mut app = state(true);
        let catalog_id = Some("qwen35-9b-q4".to_owned());
        app.selected_translation_model_id = catalog_id.clone();
        apply_local_translation_model_state(&mut app, catalog_id.clone(), true);
        // The settings command has started, but ModelSelected has not arrived.
        app.translation_ready = false;

        super::apply_idle_translation_release(&mut app, catalog_id);

        assert_eq!(app.translation_loaded_model_id, None);
        assert!(!app.translation_reload_on_next_use);
        assert!(!app.translation_path_can_start());
    }
}
