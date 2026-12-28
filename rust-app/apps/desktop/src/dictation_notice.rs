//! Says why a dictation gave no text.
//!
//! These failures used to appear only on the status line of the Settings
//! window. With that window closed the overlay simply went away, and the user
//! pressed the shortcut again and again without learning the reason.

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    MessageNotice, SettingsWindow,
    insertion_notice::{precreate, present},
    localization::{UiLocale, UiText, text},
    overlay_presenter::{OverlayContract, OverlayPresenter},
    settings_view, slint_window_handle,
};

const OVERLAY: &str = "dictation_notice_overlay";
const VISIBLE_FOR: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(500);

/// Where the user can do something about the problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Remedy {
    SoundSettings,
    Models,
    Providers,
}

impl Remedy {
    const fn label(self) -> UiText {
        match self {
            Self::SoundSettings => UiText::OpenSoundSettings,
            Self::Models => UiText::OpenModels,
            Self::Providers => UiText::OpenProviders,
        }
    }

    const fn settings_page(self) -> Option<i32> {
        match self {
            Self::SoundSettings => None,
            Self::Models => Some(3),
            Self::Providers => Some(4),
        }
    }
}

/// What to tell the user about a failed dictation, by the worker's code.
/// `None` for a recording without speech: there was nothing to lose.
pub(crate) fn failure(code: &str) -> Option<(UiText, Option<Remedy>)> {
    Some(match code {
        "no_speech" => return None,
        "recording_begin" | "recording_end" | "microphone_stream" => {
            (UiText::DictationNoMicrophone, Some(Remedy::SoundSettings))
        }
        "transcription_failed" => (UiText::DictationServiceFailed, Some(Remedy::Providers)),
        "speech_vad_unavailable" => (UiText::CloudSpeechCheckFailed, None),
        "recording_busy" => (UiText::FinishingPreviousDictation, None),
        "transcription" | "model_prepare" | "model_load" => {
            (UiText::DictationModelFailed, Some(Remedy::Models))
        }
        _ => (UiText::DictationInternalError, None),
    })
}

/// What to tell the user when the input host refuses a shortcut that types
/// text: the heading and the reason.
pub(crate) fn refused_shortcut(code: &str) -> Option<(UiText, UiText)> {
    let (heading, code) = match code.strip_prefix("insert_last_") {
        Some(code) => (UiText::DictationInsertionFailed, code),
        None => (UiText::DictationNotStarted, code),
    };
    let reason = match code {
        "protected_field" => UiText::InsertFailedProtectedField,
        "target_changed" => UiText::InsertFailedTargetChanged,
        _ => return None,
    };
    Some((heading, reason))
}

pub(crate) struct DictationNoticeController {
    window: MessageNotice,
    presenter: OverlayPresenter,
    remedy: Rc<Cell<Option<Remedy>>>,
    timer: Rc<Timer>,
}

impl DictationNoticeController {
    pub(crate) fn new(settings: slint::Weak<SettingsWindow>) -> Result<Rc<Self>, String> {
        let window = MessageNotice::new().map_err(|error| error.to_string())?;
        let presenter = OverlayPresenter::install_always_renderable(
            window.window(),
            OVERLAY,
            OverlayContract::Interactive,
            None,
        )
        .map_err(|error| format!("dictation notice initialization failed: {error}"))?;
        let controller = Rc::new(Self {
            window,
            presenter,
            remedy: Rc::default(),
            timer: Rc::new(Timer::default()),
        });
        {
            let hide = controller.hide_action();
            let remedy = Rc::clone(&controller.remedy);
            controller.window.on_primary(move || {
                hide("primary");
                match remedy.get() {
                    Some(Remedy::SoundSettings) => {
                        if let Err(error) = rust_platform_windows::open_sound_settings() {
                            rust_app_core::diagnostics::log_line(&format!(
                                "dictation_notice action=open_sound_settings result=failed error={error}"
                            ));
                        }
                    }
                    Some(remedy) => open_settings_page(&settings, remedy),
                    None => {}
                }
            });
        }
        {
            let hide = controller.hide_action();
            controller.window.on_dismiss(move || hide("dismissed"));
        }
        precreate(&controller.window, &controller.presenter, OVERLAY);
        Ok(controller)
    }

    #[cfg(feature = "screen-translation")]
    pub(crate) fn cloak_for_capture(&self) -> Result<(), String> {
        self.presenter.cloak_for_capture().map(|_| ())
    }

    fn hide_action(&self) -> impl Fn(&str) + Clone + 'static {
        let window = self.window.as_weak();
        let presenter = self.presenter.clone();
        // Weak: the timer's own callback holds this action.
        let timer = Rc::downgrade(&self.timer);
        move |reason: &str| {
            if let Some(timer) = timer.upgrade() {
                timer.stop();
            }
            if let Some(window) = window.upgrade() {
                window.set_prepared(false);
                presenter.retire(window.window(), reason);
            }
        }
    }

    pub(crate) fn show(
        &self,
        title: UiText,
        reason: &str,
        remedy: Option<Remedy>,
        locale: UiLocale,
    ) {
        rust_app_core::diagnostics::log_line(&format!(
            "dictation_notice action=show title={title:?} remedy={remedy:?}"
        ));
        self.present(text(locale, title), reason, false, remedy, locale);
    }

    /// Warns about something that has not failed yet. Returns whether it did:
    /// a message about a failure stays where it is.
    pub(crate) fn warn(
        &self,
        heading: &str,
        reason: &str,
        remedy: Remedy,
        locale: UiLocale,
    ) -> bool {
        if self.window.get_prepared() {
            return false;
        }
        rust_app_core::diagnostics::log_line(&format!(
            "dictation_notice action=warn remedy={remedy:?}"
        ));
        self.present(heading, reason, true, Some(remedy), locale)
    }

    fn present(
        &self,
        heading: &str,
        reason: &str,
        caution: bool,
        remedy: Option<Remedy>,
        locale: UiLocale,
    ) -> bool {
        self.hide("replaced");
        self.window.set_heading(heading.into());
        self.window.set_reason(reason.into());
        self.window.set_caution(caution);
        self.window.set_primary_label(
            remedy
                .map_or("", |remedy| text(locale, remedy.label()))
                .into(),
        );
        self.remedy.set(remedy);
        let shown = present(&self.window, &self.presenter, OVERLAY);
        if shown {
            self.arm_timer();
        }
        shown
    }

    /// Makes room for a message about something that did fail: every notice
    /// stands beside the pointer.
    pub(crate) fn withdraw_warning(&self) {
        if self.window.get_caution() {
            self.hide("made_room");
        }
    }

    /// The next dictation runs, so the message about the last one is over.
    pub(crate) fn hide(&self, reason: &str) {
        if self.window.get_prepared() {
            self.hide_action()(reason);
        }
    }

    fn arm_timer(&self) {
        let window = self.window.as_weak();
        let hide = self.hide_action();
        let remaining = Rc::new(Cell::new(VISIBLE_FOR));
        self.timer.start(TimerMode::Repeated, TICK, move || {
            // The notice waits while the pointer rests on it.
            if window.upgrade().is_some_and(|window| window.get_hovered()) {
                return;
            }
            let left = remaining.get().saturating_sub(TICK);
            remaining.set(left);
            if left.is_zero() {
                hide("timeout");
            }
        });
    }
}

fn open_settings_page(settings: &slint::Weak<SettingsWindow>, remedy: Remedy) {
    let (Some(settings), Some(page)) = (settings.upgrade(), remedy.settings_page()) else {
        return;
    };
    settings.set_active_page(page);
    let _ = settings_view::present_settings_window(&settings);
    if let Some(handle) = slint_window_handle(settings.window()) {
        rust_platform_windows::activate_window(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::{Remedy, failure, refused_shortcut};
    use crate::localization::UiText;

    #[test]
    fn a_failed_dictation_names_the_place_to_fix_it() {
        assert_eq!(
            failure("recording_begin"),
            Some((UiText::DictationNoMicrophone, Some(Remedy::SoundSettings)))
        );
        assert_eq!(
            failure("transcription_failed"),
            Some((UiText::DictationServiceFailed, Some(Remedy::Providers)))
        );
        assert_eq!(
            failure("transcription"),
            Some((UiText::DictationModelFailed, Some(Remedy::Models)))
        );
    }

    #[test]
    fn only_the_model_is_blamed_for_the_model() {
        assert_eq!(
            failure("history_unavailable"),
            Some((UiText::DictationInternalError, None))
        );
        assert_eq!(
            failure("recording_busy"),
            Some((UiText::FinishingPreviousDictation, None))
        );
    }

    #[test]
    fn a_refused_shortcut_says_what_did_not_happen() {
        assert_eq!(
            refused_shortcut("protected_field"),
            Some((
                UiText::DictationNotStarted,
                UiText::InsertFailedProtectedField
            ))
        );
        assert_eq!(
            refused_shortcut("insert_last_target_changed"),
            Some((
                UiText::DictationInsertionFailed,
                UiText::InsertFailedTargetChanged
            ))
        );
        assert_eq!(refused_shortcut("copy_text"), None);
    }

    #[test]
    fn a_recording_without_speech_stays_quiet() {
        assert_eq!(failure("no_speech"), None);
    }
}
