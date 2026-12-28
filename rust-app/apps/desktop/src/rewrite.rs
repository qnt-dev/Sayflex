//! One press turns a clumsy dictation into clear written text.
//!
//! The input host sends the selected text, or the last dictation that it has
//! found in the field. The language model that the user chose on the Providers
//! page rewrites it, on this computer or at a service, and the input host puts the
//! result in the same place, if the same text is still selected. In every other
//! case a notice shows the result with Insert and Copy, so nothing the user
//! wrote in the meantime is touched.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use rust_app_core::rewrite_services::{LOCAL_MODEL_WAIT, services_limit};
use rust_protocol::{
    InputHostCommand, InputHostEvent, RequestId, TargetSnapshot, TextActionIntent, Transcript,
    TranslationFailureKind, TranslationFailureReport, TranslationWorkerCommand,
    TranslationWorkerEvent,
};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    AppState, MessageNotice, RewriteNotice, SettingsWindow, WorkerKind, active_locale,
    insertion_notice::{NoticeWindow, failure_reason, precreate, present},
    localization::{UiLocale, UiText, render, text},
    overlay_presenter::{OverlayContract, OverlayPresenter},
    rewriting_view, settings_view, slint_window_handle,
    worker_supervisor::Workers,
};

const MESSAGE_OVERLAY: &str = "rewrite_message_overlay";
const RESULT_OVERLAY: &str = "rewrite_result_overlay";
const MODELS_PAGE: i32 = 3;
const PROVIDERS_PAGE: i32 = 4;
/// A warm model answers sooner than this, and a window that flashes is noise.
const PROGRESS_AFTER: Duration = Duration::from_millis(600);
/// For everything except the model, which has its own limit per text length.
const GIVE_UP_AFTER: Duration = Duration::from_secs(130);
const RESULT_VISIBLE_FOR: Duration = Duration::from_secs(45);
const MESSAGE_VISIBLE_FOR: Duration = Duration::from_secs(12);
const SHORT_MESSAGE_VISIBLE_FOR: Duration = Duration::from_secs(4);
const TICK: Duration = Duration::from_millis(200);
/// As many characters as the notice can show.
const PREVIEW_CHARACTERS: usize = 420;

impl NoticeWindow for MessageNotice {
    fn mark_prepared(&self, prepared: bool) {
        self.set_prepared(prepared);
    }
}

impl NoticeWindow for RewriteNotice {
    fn mark_prepared(&self, prepared: bool) {
        self.set_prepared(prepared);
    }
}

#[derive(Clone)]
enum Stage {
    /// The input host is reading the selection.
    Capturing,
    /// The model works on `source`, which stands in `target` or nowhere.
    Rewriting {
        source: String,
        target: Option<TargetSnapshot>,
    },
    /// The input host checks the selection and puts `rewritten` there.
    Replacing { rewritten: String },
}

struct Operation {
    request_id: RequestId,
    started: Instant,
    stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Nothing,
    Progress,
    Message { left: Duration },
    Result { left: Duration },
}

const fn waits_for(stage: &Stage) -> WorkerKind {
    match stage {
        Stage::Rewriting { .. } => WorkerKind::Translation,
        Stage::Capturing | Stage::Replacing { .. } => WorkerKind::Input,
    }
}

/// What to do with the answer of the model.
#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Unchanged,
    Replace(TargetSnapshot),
    Show,
}

fn delivery(source: &str, rewritten: &str, target: Option<TargetSnapshot>) -> Delivery {
    if source.trim().replace("\r\n", "\n") == rewritten.trim().replace("\r\n", "\n") {
        return Delivery::Unchanged;
    }
    target.map_or(Delivery::Show, Delivery::Replace)
}

pub(crate) struct RewriteController {
    message: MessageNotice,
    message_presenter: OverlayPresenter,
    result: RewriteNotice,
    result_presenter: OverlayPresenter,
    operation: RefCell<Option<Operation>>,
    /// The text behind Insert and Copy.
    offered: RefCell<Option<String>>,
    shown: Cell<Shown>,
    /// The page behind the button of the message.
    page: Cell<i32>,
    timer: Timer,
    state: Rc<RefCell<AppState>>,
    workers: Rc<Workers>,
    settings: slint::Weak<SettingsWindow>,
}

impl RewriteController {
    pub(crate) fn new(
        state: &Rc<RefCell<AppState>>,
        workers: &Rc<Workers>,
        settings: slint::Weak<SettingsWindow>,
    ) -> Result<Rc<Self>, String> {
        let message = MessageNotice::new().map_err(|error| error.to_string())?;
        let result = RewriteNotice::new().map_err(|error| error.to_string())?;
        let presenter = |window: &slint::Window, name| {
            OverlayPresenter::install_always_renderable(
                window,
                name,
                OverlayContract::Interactive,
                None,
            )
            .map_err(|error| format!("rewrite notice initialization failed: {error}"))
        };
        let controller = Rc::new(Self {
            message_presenter: presenter(message.window(), MESSAGE_OVERLAY)?,
            result_presenter: presenter(result.window(), RESULT_OVERLAY)?,
            message,
            result,
            operation: RefCell::default(),
            offered: RefCell::default(),
            shown: Cell::new(Shown::Nothing),
            page: Cell::new(MODELS_PAGE),
            timer: Timer::default(),
            state: Rc::clone(state),
            workers: Rc::clone(workers),
            settings,
        });
        controller.wire();
        precreate(
            &controller.message,
            &controller.message_presenter,
            MESSAGE_OVERLAY,
        );
        precreate(
            &controller.result,
            &controller.result_presenter,
            RESULT_OVERLAY,
        );
        Ok(controller)
    }

    fn wire(self: &Rc<Self>) {
        // Weak: the windows belong to the controller.
        let on = |action: fn(&Self)| {
            let controller = Rc::downgrade(self);
            move || {
                if let Some(controller) = controller.upgrade() {
                    action(&controller);
                }
            }
        };
        self.message.on_dismiss(on(|controller| {
            controller.cancel("dismissed");
            controller.hide("dismissed");
        }));
        self.message.on_primary(on(|controller| {
            controller.hide("open_settings");
            if let Some(settings) = controller.settings.upgrade() {
                settings.set_active_page(controller.page.get());
                let _ = settings_view::present_settings_window(&settings);
                if let Some(handle) = slint_window_handle(settings.window()) {
                    rust_platform_windows::activate_window(handle);
                }
            }
        }));
        self.result.on_dismiss(on(|controller| {
            controller.offered.borrow_mut().take();
            controller.hide("dismissed");
        }));
        self.result.on_copy(on(|controller| {
            controller.hide("copy");
            if let Some(text) = controller.offered.borrow_mut().take() {
                let _ = controller.workers.input.send(&InputHostCommand::CopyText {
                    request_id: RequestId::new(),
                    text,
                });
            }
        }));
        self.result.on_insert(on(|controller| {
            controller.hide("insert");
            if let Some(text) = controller.offered.borrow_mut().take() {
                controller.insert(text);
            }
        }));
        let tick = on(Self::tick);
        self.timer.start(TimerMode::Repeated, TICK, tick);
        self.timer.stop();
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn cloak_for_capture(&self) -> Result<(), String> {
        self.message_presenter.cloak_for_capture()?;
        self.result_presenter.cloak_for_capture().map(|_| ())
    }

    fn locale(&self) -> UiLocale {
        active_locale(self.state.borrow().ui_locale)
    }

    /// Takes the events of a rewrite. False for every other event.
    pub(crate) fn handle_input(&self, event: &InputHostEvent) -> bool {
        match event {
            InputHostEvent::SelectionCaptureStarted {
                request_id,
                intent: TextActionIntent::Rewrite,
                ..
            } => {
                self.cancel("replaced");
                self.hide("new_request");
                self.begin(*request_id, Stage::Capturing);
            }
            InputHostEvent::SelectionCaptured {
                request_id,
                intent: TextActionIntent::Rewrite,
                target,
                text,
                ..
            } => {
                if self.is_current(*request_id) {
                    self.rewrite(*request_id, text.clone(), Some(*target));
                }
            }
            InputHostEvent::SelectionCaptureFailed {
                request_id,
                nothing_selected,
                ..
            } if self.is_current(*request_id) => {
                if *nothing_selected {
                    self.rewrite_last_transcript(*request_id);
                } else {
                    // Something may be selected. Another text would be a surprise.
                    self.finish(*request_id, "unreadable");
                    self.explain(UiText::RewriteUnreadable, MESSAGE_VISIBLE_FOR);
                }
            }
            InputHostEvent::SelectionReplaced { request_id } if self.is_current(*request_id) => {
                self.finish(*request_id, "replaced");
                self.hide("replaced");
            }
            InputHostEvent::Failed {
                request_id: Some(request_id),
                code,
                ..
            } if self.is_current(*request_id) => {
                let Some(operation) = self.operation.borrow_mut().take() else {
                    return true;
                };
                log(*request_id, code);
                match operation.stage {
                    Stage::Replacing { rewritten } => {
                        let reason =
                            failure_reason(code).unwrap_or(UiText::InsertFailedNotDelivered);
                        self.offer(rewritten, reason);
                    }
                    Stage::Capturing | Stage::Rewriting { .. } => {
                        self.explain(UiText::RewriteUnreadable, MESSAGE_VISIBLE_FOR);
                    }
                }
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn handle_translation(&self, event: &TranslationWorkerEvent) -> bool {
        match event {
            TranslationWorkerEvent::Rewritten {
                request_id,
                text,
                provider_id,
                processing_duration_ms,
            } => {
                rust_app_core::diagnostics::log_line(&format!(
                    "rewrite request={request_id} stage=rewritten by={} model_ms={processing_duration_ms}",
                    provider_id.as_deref().unwrap_or("local")
                ));
                self.deliver(*request_id, text.clone());
            }
            TranslationWorkerEvent::RequestFailed {
                request_id,
                failure,
            } if self.is_current(*request_id) => {
                log(*request_id, &format!("failed kind={:?}", failure.kind));
                self.operation.borrow_mut().take();
                self.explain_failure(failure);
            }
            TranslationWorkerEvent::Cancelled { request_id } if self.is_current(*request_id) => {
                // The user's own cancel has already ended the operation here.
                self.finish(*request_id, "cancelled");
                self.explain(UiText::RewriteFailed, MESSAGE_VISIBLE_FOR);
            }
            _ => return false,
        }
        true
    }

    /// The program that had the text ended before it answered.
    pub(crate) fn worker_exited(&self, kind: WorkerKind) {
        let lost = self
            .operation
            .borrow()
            .as_ref()
            .is_some_and(|operation| waits_for(&operation.stage) == kind);
        if !lost {
            return;
        }
        let Some(operation) = self.operation.borrow_mut().take() else {
            return;
        };
        log(operation.request_id, "worker_exited");
        match operation.stage {
            Stage::Capturing => self.explain(UiText::RewriteUnreadable, MESSAGE_VISIBLE_FOR),
            Stage::Rewriting { .. } => self.explain(UiText::RewriteFailed, MESSAGE_VISIBLE_FOR),
            Stage::Replacing { rewritten } => {
                self.offer(rewritten, UiText::InsertFailedNotDelivered);
            }
        }
    }

    /// Whether one of its two notices is on the screen.
    pub(crate) fn is_shown(&self) -> bool {
        self.message.get_prepared() || self.result.get_prepared()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.operation.borrow().is_some()
    }

    fn is_current(&self, request_id: RequestId) -> bool {
        self.operation
            .borrow()
            .as_ref()
            .is_some_and(|operation| operation.request_id == request_id)
    }

    fn begin(&self, request_id: RequestId, stage: Stage) {
        *self.operation.borrow_mut() = Some(Operation {
            request_id,
            started: Instant::now(),
            stage,
        });
        self.timer.restart();
    }

    fn rewrite_last_transcript(&self, request_id: RequestId) {
        let (unfinished, last) = {
            let state = self.state.borrow();
            (
                state.dictation_in_progress(),
                state
                    .latest_transcript()
                    .map(|transcript| transcript.text.clone()),
            )
        };
        if unfinished {
            self.finish(request_id, "dictation_unfinished");
            self.explain(UiText::RewriteDictationUnfinished, MESSAGE_VISIBLE_FOR);
        } else if let Some(text) = last {
            self.rewrite(request_id, text, None);
        } else {
            self.finish(request_id, "nothing_to_rewrite");
            self.explain(UiText::RewriteNothingToRewrite, MESSAGE_VISIBLE_FOR);
        }
    }

    fn rewrite(&self, request_id: RequestId, source: String, target: Option<TargetSnapshot>) {
        // The local model answers nothing before the download has ended.
        let waits_for_download = {
            let state = self.state.borrow();
            state.rewrite_service().is_none() && state.translation_model_is_downloading()
        };
        if waits_for_download {
            self.finish(request_id, "model_is_downloading");
            self.explain(UiText::RewriteModelIsDownloading, MESSAGE_VISIBLE_FOR);
            return;
        }
        rust_app_core::diagnostics::log_line(&format!(
            "rewrite request={request_id} stage=started chars={} in_place={}",
            source.chars().count(),
            target.is_some()
        ));
        let sent = self
            .workers
            .translation
            .send(&TranslationWorkerCommand::Rewrite {
                request_id,
                text: source.clone(),
            });
        if let Err(error) = sent {
            self.finish(request_id, &format!("not_sent error={error}"));
            self.explain(UiText::RewriteFailed, MESSAGE_VISIBLE_FOR);
            return;
        }
        if let Some(operation) = self.operation.borrow_mut().as_mut() {
            operation.stage = Stage::Rewriting { source, target };
        }
    }

    fn deliver(&self, request_id: RequestId, rewritten: String) {
        let Some((source, target)) =
            self.operation
                .borrow()
                .as_ref()
                .and_then(|operation| match &operation.stage {
                    Stage::Rewriting { source, target } if operation.request_id == request_id => {
                        Some((source.clone(), *target))
                    }
                    _ => None,
                })
        else {
            return;
        };
        match delivery(&source, &rewritten, target) {
            Delivery::Unchanged => {
                self.finish(request_id, "unchanged");
                self.explain(UiText::RewriteAlreadyClear, SHORT_MESSAGE_VISIBLE_FOR);
            }
            Delivery::Show => {
                self.finish(request_id, "shown");
                self.offer(rewritten, UiText::RewriteOfLastDictation);
            }
            Delivery::Replace(target) => {
                let sent = self
                    .workers
                    .input
                    .send(&InputHostCommand::ReplaceSelection {
                        request_id,
                        target,
                        text: rewritten.clone(),
                        expected: Some(source),
                    });
                if sent.is_err() {
                    self.finish(request_id, "not_replaced");
                    self.offer(rewritten, UiText::InsertFailedNotDelivered);
                } else if let Some(operation) = self.operation.borrow_mut().as_mut() {
                    operation.stage = Stage::Replacing { rewritten };
                }
            }
        }
    }

    /// Puts the text where the user is now, as Insert in the other notices.
    /// It gets a session of its own, so a failure shows this text again.
    fn insert(&self, text: String) {
        let transcript = Transcript::of_text(text);
        self.state
            .borrow_mut()
            .transcripts
            .insert(transcript.session_id, transcript.clone());
        let _ = self
            .workers
            .input
            .send(&InputHostCommand::InsertIntoForeground { transcript });
    }

    fn cancel(&self, reason: &str) {
        let Some(operation) = self.operation.borrow_mut().take() else {
            return;
        };
        log(operation.request_id, reason);
        if matches!(operation.stage, Stage::Rewriting { .. }) {
            let _ = self
                .workers
                .translation
                .send(&TranslationWorkerCommand::Cancel {
                    request_id: operation.request_id,
                });
        }
    }

    fn finish(&self, request_id: RequestId, result: &str) {
        self.operation.borrow_mut().take();
        log(request_id, result);
    }

    fn explain_failure(&self, failure: &TranslationFailureReport) {
        // Which page helps, if any.
        let (reason, page) = match (&failure.kind, &failure.provider_id) {
            (TranslationFailureKind::LocalModelMissing, _) => {
                (UiText::RewriteNeedsModel, Some(MODELS_PAGE))
            }
            (TranslationFailureKind::NoProviderAvailable, _) => {
                (UiText::RewriteNoProvider, Some(PROVIDERS_PAGE))
            }
            (TranslationFailureKind::Rejected, _) => (UiText::RewriteRefused, None),
            (TranslationFailureKind::UnsupportedRequest, _) => (UiText::RewriteTooLong, None),
            (kind, Some(_)) => (
                rewriting_view::failure_text(kind).unwrap_or(UiText::RewriteFailed),
                Some(PROVIDERS_PAGE),
            ),
            _ => (UiText::RewriteFailed, None),
        };
        let locale = self.locale();
        let button = match page {
            Some(MODELS_PAGE) => text(locale, UiText::OpenModels),
            Some(_) => text(locale, UiText::OpenProviders),
            None => "",
        };
        self.message.set_primary_label(button.into());
        self.page.set(page.unwrap_or(MODELS_PAGE));
        let left = if page.is_some() {
            RESULT_VISIBLE_FOR
        } else {
            MESSAGE_VISIBLE_FOR
        };
        self.show_message(
            UiText::RewriteNotDone,
            reason,
            failure.provider_id.as_deref(),
            Shown::Message { left },
        );
    }

    fn explain(&self, reason: UiText, left: Duration) {
        self.message.set_primary_label("".into());
        self.show_message(
            UiText::RewriteNotDone,
            reason,
            None,
            Shown::Message { left },
        );
    }

    /// `service` is the service that `reason` names.
    fn show_message(&self, title: UiText, reason: UiText, service: Option<&str>, shown: Shown) {
        self.hide("replaced");
        let locale = self.locale();
        let working = shown == Shown::Progress;
        rust_app_core::diagnostics::log_line(&format!(
            "rewrite_notice action=show text={reason:?}"
        ));
        let service = service.map(|id| rewriting_view::display_name(id, locale));
        let reason = render(
            locale,
            reason,
            &[("provider", service.as_deref().unwrap_or_default())],
        );
        self.message.set_working(working);
        self.message.set_heading(text(locale, title).into());
        self.message.set_reason(reason.clone().into());
        if present(&self.message, &self.message_presenter, MESSAGE_OVERLAY) {
            self.shown.set(shown);
            self.timer.restart();
        } else if !working {
            // Without the notice the status line is the last place to say it.
            crate::set_status_problem(&self.settings, &reason);
        }
    }

    fn offer(&self, rewritten: String, reason: UiText) {
        self.hide("replaced");
        let locale = self.locale();
        self.result.set_reason(text(locale, reason).into());
        self.result.set_preview(preview(&rewritten).into());
        *self.offered.borrow_mut() = Some(rewritten.trim().to_owned());
        rust_app_core::diagnostics::log_line(&format!(
            "rewrite_notice action=offer text={reason:?}"
        ));
        if present(&self.result, &self.result_presenter, RESULT_OVERLAY) {
            self.shown.set(Shown::Result {
                left: RESULT_VISIBLE_FOR,
            });
            self.timer.restart();
        } else {
            self.offered.borrow_mut().take();
            crate::set_status_problem(&self.settings, text(locale, reason));
        }
    }

    fn hide(&self, reason: &str) {
        match self.shown.replace(Shown::Nothing) {
            Shown::Nothing => {}
            Shown::Progress | Shown::Message { .. } => {
                self.message.set_prepared(false);
                self.message_presenter.retire(self.message.window(), reason);
            }
            Shown::Result { .. } => {
                self.result.set_prepared(false);
                self.result_presenter.retire(self.result.window(), reason);
            }
        }
    }

    fn tick(&self) {
        // The operation is not borrowed while a notice changes.
        let running = self.operation.borrow().as_ref().map(|operation| {
            let limit = match &operation.stage {
                Stage::Rewriting { source, .. } => {
                    // The local model starts after the services have failed.
                    let services = if self.state.borrow().rewrite_service().is_some() {
                        services_limit(source.chars().count()) + LOCAL_MODEL_WAIT
                    } else {
                        Duration::ZERO
                    };
                    crate::translation_deadline(source) + services
                }
                _ => GIVE_UP_AFTER,
            };
            (operation.request_id, operation.started.elapsed(), limit)
        });
        match (self.shown.get(), running) {
            (Shown::Nothing, None) => self.timer.stop(),
            (_, Some((request_id, elapsed, limit))) if elapsed >= limit => {
                let stage = self
                    .operation
                    .borrow()
                    .as_ref()
                    .map(|operation| operation.stage.clone());
                self.cancel("timeout");
                log(request_id, "gave_up");
                match stage {
                    // The text is ready, only its place is unknown.
                    Some(Stage::Replacing { rewritten }) => {
                        self.offer(rewritten, UiText::InsertFailedUnconfirmed);
                    }
                    Some(Stage::Capturing) => {
                        self.explain(UiText::RewriteUnreadable, MESSAGE_VISIBLE_FOR);
                    }
                    _ => self.explain(UiText::RewriteFailed, MESSAGE_VISIBLE_FOR),
                }
            }
            (Shown::Progress, None) => self.hide("finished"),
            (Shown::Nothing, Some((_, elapsed, _))) if elapsed >= PROGRESS_AFTER => {
                self.message.set_primary_label("".into());
                let service = self
                    .state
                    .borrow()
                    .rewrite_service()
                    .map(|entry| entry.id.clone());
                let reason = if service.is_some() {
                    UiText::RewriteSentTo
                } else {
                    UiText::RewriteFirstTimeIsSlower
                };
                self.show_message(
                    UiText::RewriteInProgress,
                    reason,
                    service.as_deref(),
                    Shown::Progress,
                );
            }
            (Shown::Message { left }, _) if !self.message.get_hovered() => {
                self.count_down(left, |left| Shown::Message { left });
            }
            (Shown::Result { left }, _) if !self.result.get_hovered() => {
                self.count_down(left, |left| Shown::Result { left });
            }
            _ => {}
        }
    }

    fn count_down(&self, left: Duration, shown: impl FnOnce(Duration) -> Shown) {
        let left = left.saturating_sub(TICK);
        if left.is_zero() {
            self.offered.borrow_mut().take();
            self.hide("timeout");
        } else {
            self.shown.set(shown(left));
        }
    }
}

fn log(request_id: RequestId, stage: &str) {
    rust_app_core::diagnostics::log_line(&format!("rewrite request={request_id} stage={stage}"));
}

/// The text as the notice shows it. Insert and Copy use the whole text.
pub(crate) fn preview(rewritten: &str) -> String {
    let rewritten = rewritten.trim();
    if rewritten.chars().count() <= PREVIEW_CHARACTERS {
        return rewritten.to_owned();
    }
    let mut shown = rewritten
        .chars()
        .take(PREVIEW_CHARACTERS)
        .collect::<String>();
    shown.push('…');
    shown
}

#[cfg(test)]
mod tests {
    use super::{Delivery, PREVIEW_CHARACTERS, delivery, preview};
    use rust_protocol::TargetSnapshot;

    #[test]
    fn only_a_changed_text_with_a_place_is_replaced() {
        let target = TargetSnapshot {
            process_id: 7,
            ..TargetSnapshot::default()
        };
        assert_eq!(
            delivery("ну привет", "Привет.", Some(target)),
            Delivery::Replace(target)
        );
        assert_eq!(delivery("ну привет", "Привет.", None), Delivery::Show);
        for (source, rewritten) in [("Привет. ", "Привет."), ("One.\r\nTwo.", "One.\nTwo.")]
        {
            assert_eq!(
                delivery(source, rewritten, Some(target)),
                Delivery::Unchanged
            );
        }
    }

    #[test]
    fn a_long_result_is_shortened_only_on_screen() {
        assert_eq!(preview(" Привет. "), "Привет.");
        let shown = preview(&"слово ".repeat(200));
        assert_eq!(shown.chars().count(), PREVIEW_CHARACTERS + 1);
        assert!(shown.ends_with('…'));
    }
}
