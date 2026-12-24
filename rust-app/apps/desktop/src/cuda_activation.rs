//! Activating a newly installed accelerator uses the normal worker lifecycle.
use std::{cell::RefCell, rc::Rc};

use crate::{
    AppState, SettingsWindow, active_locale,
    localization::{UiText, text},
    settings_document::save_settings,
    settings_view::sync_action_settings,
    speech_backend::{SpeechBackend, SpeechBackendPreference},
    worker_supervisor::Workers,
};

pub(crate) fn activate(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) -> Result<(), String> {
    {
        let app = state.borrow();
        if app.speech_worker_is_in_use() || !app.speech_worker_ready {
            return Err(text(active_locale(app.ui_locale), UiText::CudaActivationBusy).to_owned());
        }
    }
    let active = workers.switch_speech_backend(SpeechBackendPreference::Cuda)?;
    {
        let mut app = state.borrow_mut();
        app.forget_speech_worker();
        app.speech_backend_preference = SpeechBackendPreference::Cuda;
        app.speech_backend_active = Some(active);
    }
    sync_action_settings(settings, state);
    crate::initialize_speech_worker(workers, &state.borrow()).map_err(|error| error.to_string())?;
    save_settings(&state.borrow()).map_err(|error| error.to_string())?;
    if active != SpeechBackend::Cuda {
        return Err(text(
            active_locale(state.borrow().ui_locale),
            UiText::CudaActivationFallback,
        )
        .to_owned());
    }
    Ok(())
}
