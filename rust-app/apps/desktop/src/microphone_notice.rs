//! Says that the microphone is open but silent.
//!
//! A muted headset or the wrong default device used to look like a working
//! dictation: the overlay was up, the user spoke, and nothing came out. The
//! speech worker notices the silence, and this notice names the device while
//! the user can still do something about it.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use rust_protocol::SessionId;
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    MicrophoneNotice,
    insertion_notice::{NoticeWindow, precreate, present},
    localization::{UiLocale, UiText, render, text},
    overlay_presenter::{OverlayContract, OverlayPresenter},
};

const OVERLAY: &str = "microphone_notice_overlay";
const VISIBLE_FOR: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(500);

impl NoticeWindow for MicrophoneNotice {
    fn mark_prepared(&self, prepared: bool) {
        self.set_prepared(prepared);
    }
}

pub(crate) struct MicrophoneNoticeController {
    window: MicrophoneNotice,
    presenter: OverlayPresenter,
    session: Rc<RefCell<Option<SessionId>>>,
    timer: Rc<Timer>,
}

impl MicrophoneNoticeController {
    pub(crate) fn new() -> Result<Rc<Self>, String> {
        let window = MicrophoneNotice::new().map_err(|error| error.to_string())?;
        let presenter = OverlayPresenter::install_always_renderable(
            window.window(),
            OVERLAY,
            OverlayContract::Interactive,
            None,
        )
        .map_err(|error| format!("microphone notice initialization failed: {error}"))?;
        let controller = Rc::new(Self {
            window,
            presenter,
            session: Rc::default(),
            timer: Rc::new(Timer::default()),
        });
        {
            let hide = controller.hide_action();
            controller.window.on_open_settings(move || {
                hide("open_settings");
                if let Err(error) = rust_platform_windows::open_sound_settings() {
                    rust_app_core::diagnostics::log_line(&format!(
                        "microphone_notice action=open_settings result=failed error={error}"
                    ));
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
        let session = Rc::clone(&self.session);
        // Weak: the timer's own callback holds this action.
        let timer = Rc::downgrade(&self.timer);
        move |reason: &str| {
            if let Some(timer) = timer.upgrade() {
                timer.stop();
            }
            session.borrow_mut().take();
            if let Some(window) = window.upgrade() {
                window.set_prepared(false);
                presenter.retire(window.window(), reason);
            }
        }
    }

    pub(crate) fn show(&self, session_id: SessionId, microphone: &str, locale: UiLocale) {
        if self.window.get_prepared() {
            self.hide_action()("replaced");
        }
        // The device name stays out of the log: headsets often carry the name
        // of their owner.
        rust_app_core::diagnostics::log_line(&format!(
            "microphone_notice action=show session={session_id}"
        ));
        self.window.set_reason(reason(locale, microphone).into());
        if present(&self.window, &self.presenter, OVERLAY) {
            *self.session.borrow_mut() = Some(session_id);
            self.arm_timer();
        }
    }

    pub(crate) fn is_shown(&self) -> bool {
        self.window.get_prepared()
    }

    /// Sound arrived after all, so the message about this recording is wrong.
    pub(crate) fn resolve(&self, session_id: SessionId) {
        if *self.session.borrow() == Some(session_id) {
            self.hide_action()("sound_arrived");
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

pub(crate) fn reason(locale: UiLocale, microphone: &str) -> String {
    let microphone = microphone.trim();
    if microphone.is_empty() {
        return text(locale, UiText::SilentUnnamedMicrophone).to_owned();
    }
    render(
        locale,
        UiText::SilentMicrophone,
        &[("microphone", microphone)],
    )
}

#[cfg(test)]
mod tests {
    use super::reason;
    use crate::localization::UiLocale;

    #[test]
    fn the_message_names_the_device_when_windows_does() {
        assert!(reason(UiLocale::English, "Headset").starts_with("“Headset” gives no sound."));
        assert_eq!(
            reason(UiLocale::English, "  "),
            "It may be muted, or Windows may be using the wrong microphone."
        );
    }
}
