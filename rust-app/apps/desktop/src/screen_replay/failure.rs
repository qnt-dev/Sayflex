//! Inspect-only checks of recoverable failures at the normal desktop entry points.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use rust_protocol::{InputHostEvent, RequestId};
use slint::ComponentHandle;

use super::{ReplayPhase, ScreenReplayProbe};
use crate::{RuntimeUi, UiText, handle_input_event, slint_window_handle, state_text};

#[cfg(windows)]
pub(crate) mod manual_archive;

#[derive(Clone, Copy)]
pub(crate) enum FailureReplay {
    NoText,
    MissingImage {
        older_capture: RequestId,
    },
    #[cfg(windows)]
    ManualArchiveRetry {
        capture: RequestId,
    },
}

impl FailureReplay {
    pub(super) fn from_environment(older_capture: RequestId) -> Result<Option<Self>, String> {
        match std::env::var("SAYFLEX_SCREEN_REPLAY_FAILURE").as_deref() {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok("no-text") => Ok(Some(Self::NoText)),
            Ok("missing-image") => Ok(Some(Self::MissingImage { older_capture })),
            #[cfg(windows)]
            Ok("manual-archive-retry") => Ok(Some(Self::ManualArchiveRetry {
                capture: older_capture,
            })),
            _ => Err("unknown screen replay failure scenario".into()),
        }
    }

    pub(crate) fn drive(self, runtime: &RuntimeUi, probe: &RefCell<ScreenReplayProbe>) {
        #[cfg(windows)]
        if let Self::ManualArchiveRetry { capture } = self {
            manual_archive::drive(capture, runtime, probe);
            return;
        }
        let Some(settings) = runtime.settings.upgrade() else {
            return;
        };
        let mut replay = probe.borrow_mut();
        if replay.final_result.is_some() {
            return;
        }
        if replay.started.elapsed() >= Duration::from_secs(35) {
            replay.finish(Err(format!(
                "expected failure not presented; settings status={}",
                settings.get_indicator_status()
            )));
            return;
        }
        if matches!(replay.phase, ReplayPhase::Ready) {
            match self {
                Self::NoText => {
                    if !runtime.state.borrow().translation_path_ready() {
                        return;
                    }
                    let request_id = RequestId::new();
                    replay.request_id = Some(request_id);
                    replay.phase = ReplayPhase::Awaiting(Instant::now());
                    replay.record(format!("blank replay request={request_id} started"));
                    drop(replay);
                    handle_input_event(
                        InputHostEvent::ScreenCaptureRequested { request_id },
                        runtime,
                    );
                }
                Self::MissingImage { .. } => {
                    replay.phase = ReplayPhase::Awaiting(Instant::now());
                    replay.record("settings Open Latest invoked");
                    drop(replay);
                    settings.invoke_open_latest_screen_translation();
                }
                #[cfg(windows)]
                Self::ManualArchiveRetry { .. } => {
                    unreachable!("manual archive replay has its own driver")
                }
            }
            return;
        }

        let message = match self {
            Self::NoText => {
                let Some(id) = replay.request_id else { return };
                if replay.translation_dispatched {
                    replay.finish(Err("blank capture dispatched a translation".into()));
                    return;
                }
                let Some(slot) = runtime.translation_previews.borrow().slot_for_request(id) else {
                    return;
                };
                if slot.preview.get_processing()
                    || !slot.preview.get_prepared()
                    || !slint_window_handle(slot.preview.window())
                        .is_some_and(|handle| slot.presenter.is_presented_at(handle))
                {
                    return;
                }
                let expected = state_text(&runtime.state, UiText::ScreenOcrNoText);
                if slot.preview.get_translated_text() != expected {
                    replay.finish(Err("blank capture preview showed the wrong outcome".into()));
                    return;
                }
                expected
            }
            Self::MissingImage { older_capture } => {
                if runtime
                    .screen_result_windows
                    .borrow()
                    .slot_for_request(older_capture)
                    .is_some()
                {
                    replay.finish(Err("Open Latest reopened the previous capture".into()));
                    return;
                }
                state_text(&runtime.state, UiText::ScreenImageUnavailable)
            }
            #[cfg(windows)]
            Self::ManualArchiveRetry { .. } => {
                unreachable!("manual archive replay has its own driver")
            }
        };
        if settings.get_status_is_a_problem() && settings.get_indicator_status() == message {
            replay.record(format!(
                "expected native failure presented status={message}"
            ));
            replay.finish(Ok(()));
        }
    }
}
