//! Tells the user about a newer SayFlex and installs it on their click.

use std::{
    cell::RefCell,
    path::PathBuf,
    process::Command,
    rc::Rc,
    thread,
    time::{Duration, SystemTime},
};

use rust_model_manager::{
    AppUpdate, CancelToken, HttpFetcher, ModelInstallError, UpdateFeed, remove_used_updates,
};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    AppState, AppTray, RuntimeEvent, SettingsWindow, Workers, dispatch_runtime_event,
    localization::UiText, settings_document::save_settings, settings_projection::human_size,
    state_message, state_text,
};

/// Windows and the models start first.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// A computer that slept does not count the hours. This notices the day after.
const LOOK_AT_CLOCK_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Idle,
    Newest,
    CheckFailed,
    Available {
        update: AppUpdate,
        problem: Option<UiText>,
    },
    Downloading {
        update: AppUpdate,
        percent: u8,
        cancel: CancelToken,
    },
    Ready {
        update: AppUpdate,
        installer: PathBuf,
        problem: Option<UiText>,
    },
    Starting {
        update: AppUpdate,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    ByUser,
    /// The daily check. Nobody waits for it.
    ByClock,
}

#[derive(Debug)]
pub(crate) enum UpdateEvent {
    InstallAsked,
    Checked(Result<Option<AppUpdate>, String>),
    Progress(u8),
    /// `Ok(None)`: the user cancelled.
    Downloaded(Result<Option<PathBuf>, String>),
    Started(Result<(), String>),
}

#[derive(Debug, Default)]
pub(crate) struct Updates {
    stage: Stage,
    checking: Option<Asked>,
    last_check: Option<SystemTime>,
}

impl Updates {
    /// The program is about to end.
    pub(crate) const fn is_installing(&self) -> bool {
        matches!(self.stage, Stage::Starting { .. })
    }

    const fn is_known(&self) -> bool {
        matches!(
            self.stage,
            Stage::Available { .. }
                | Stage::Downloading { .. }
                | Stage::Ready { .. }
                | Stage::Starting { .. }
        )
    }

    /// Whether a day has passed and nothing is going on. A clock that was set
    /// back counts as a day.
    fn check_is_due(&self, now: SystemTime) -> bool {
        let resting = matches!(
            self.stage,
            Stage::Idle
                | Stage::Newest
                | Stage::CheckFailed
                | Stage::Available { .. }
                | Stage::Ready { .. }
        );
        resting
            && self.checking.is_none()
            && self.last_check.is_none_or(|last| {
                now.duration_since(last)
                    .map_or(true, |passed| passed >= CHECK_EVERY)
            })
    }

    fn apply(&mut self, event: UpdateEvent) {
        if let UpdateEvent::Checked(result) = event {
            let asked = self.checking.take();
            match (&self.stage, &result) {
                (Stage::Downloading { .. } | Stage::Starting { .. }, _) => return,
                // Only a still newer version replaces the one that is ready.
                (Stage::Ready { update, .. }, Ok(Some(newer)))
                    if newer.version != update.version => {}
                (Stage::Ready { .. }, _) => return,
                _ => {}
            }
            match result {
                Ok(Some(update)) => {
                    self.stage = Stage::Available {
                        update,
                        problem: None,
                    };
                }
                Ok(None) => self.stage = Stage::Newest,
                Err(_) if asked == Some(Asked::ByUser) => self.stage = Stage::CheckFailed,
                Err(_) => {}
            }
            return;
        }
        self.stage = match (std::mem::take(&mut self.stage), event) {
            (Stage::Downloading { update, cancel, .. }, UpdateEvent::Progress(percent)) => {
                Stage::Downloading {
                    update,
                    percent,
                    cancel,
                }
            }
            (Stage::Downloading { update, .. }, UpdateEvent::Downloaded(result)) => match result {
                Ok(Some(installer)) => Stage::Ready {
                    update,
                    installer,
                    problem: None,
                },
                Ok(None) => Stage::Available {
                    update,
                    problem: None,
                },
                Err(_) => Stage::Available {
                    update,
                    problem: Some(UiText::UpdateDownloadFailed),
                },
            },
            // The file changed or is gone: download it again.
            (Stage::Starting { update, .. }, UpdateEvent::Started(Err(_))) => Stage::Available {
                update,
                problem: Some(UiText::UpdateInstallFailed),
            },
            (stage, _) => stage,
        };
    }
}

/// Only a copy that the installer put there can be replaced by an installer.
fn supported() -> bool {
    if rust_app_core::product::is_test_build() {
        return false;
    }
    cfg!(debug_assertions) || installed_folder().is_some()
}

/// The folder of this program when Setup has put it there.
fn installed_folder() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let folder = program.parent()?;
    folder
        .join("unins000.exe")
        .is_file()
        .then(|| folder.to_path_buf())
}

/// Where About sits in the settings window.
pub(crate) const ABOUT_PAGE: i32 = 10;

fn folder() -> PathBuf {
    rust_app_core::product::data_root().join("updates")
}

fn log(action: &str, result: &str) {
    rust_app_core::diagnostics::log_line(&format!("app_update action={action} result={result}"));
}

pub(crate) fn sync(
    settings: &slint::Weak<SettingsWindow>,
    tray: &slint::Weak<AppTray>,
    state: &Rc<RefCell<AppState>>,
) {
    let automatic = state.borrow().check_for_updates;
    let app = state.borrow();
    let message = |text, update: &AppUpdate, percent: u8| {
        state_message(
            state,
            text,
            &[
                ("version", &update.version),
                ("size", &human_size(update.bytes)),
                ("percent", &percent.to_string()),
            ],
        )
    };
    let (key, text) = match &app.updates.stage {
        _ if app.updates.checking == Some(Asked::ByUser) => (
            "checking",
            state_text(state, UiText::UpdateChecking).to_owned(),
        ),
        Stage::Idle if automatic => (
            "idle",
            state_text(state, UiText::UpdatesAreChecked).to_owned(),
        ),
        Stage::Idle => (
            "idle",
            state_text(state, UiText::UpdatesOnRequest).to_owned(),
        ),
        Stage::Newest => ("idle", state_text(state, UiText::UpdateNone).to_owned()),
        Stage::CheckFailed => (
            "idle",
            state_text(state, UiText::UpdateCheckFailed).to_owned(),
        ),
        Stage::Available { update, problem } => (
            "available",
            problem.map_or_else(
                || message(UiText::UpdateAvailable, update, 0),
                |problem| state_text(state, problem).to_owned(),
            ),
        ),
        Stage::Downloading {
            update, percent, ..
        } => (
            "downloading",
            message(UiText::UpdateDownloading, update, *percent),
        ),
        Stage::Ready {
            update, problem, ..
        } => (
            "ready",
            problem.map_or_else(
                || message(UiText::UpdateReady, update, 0),
                |problem| state_text(state, problem).to_owned(),
            ),
        ),
        Stage::Starting { update } => ("starting", message(UiText::UpdateReady, update, 0)),
    };
    let known = app.updates.is_known();
    drop(app);
    if let Some(settings) = settings.upgrade() {
        settings.set_update_state(key.into());
        settings.set_update_text(text.into());
        settings.set_update_automatic(automatic);
        settings.set_update_known(known);
    }
    if let Some(tray) = tray.upgrade() {
        tray.set_update_known(known);
    }
}

fn check(asked: Asked, state: &Rc<RefCell<AppState>>) {
    let clean = {
        let updates = &mut state.borrow_mut().updates;
        if updates.checking.replace(asked).is_some() {
            // The answer that is on its way serves both.
            return;
        }
        updates.last_check = Some(SystemTime::now());
        !updates.is_known()
    };
    in_background("app-update-check", UpdateEvent::Checked, move || {
        if clean {
            // An earlier installer has done its work, or was never started.
            let _ = remove_used_updates(&folder(), env!("CARGO_PKG_VERSION"));
        }
        let fetcher = HttpFetcher::new("update-check").map_err(|error| error.to_string())?;
        UpdateFeed::default()
            .newer_than(env!("CARGO_PKG_VERSION"), &fetcher)
            .map_err(|error| error.to_string())
    });
}

/// Runs `work` on its own thread and reports its result, also when the thread
/// cannot start or panics: the page would wait forever otherwise.
fn in_background<T: Send + 'static>(
    name: &str,
    event: fn(Result<T, String>) -> UpdateEvent,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) {
    let started = thread::Builder::new().name(name.to_owned()).spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err("the thread panicked".to_owned()));
        dispatch_runtime_event(RuntimeEvent::Update(event(result)));
    });
    if let Err(error) = started {
        dispatch_runtime_event(RuntimeEvent::Update(event(Err(error.to_string()))));
    }
}

fn download(state: &Rc<RefCell<AppState>>) {
    let updates = &mut state.borrow_mut().updates;
    let update = match std::mem::take(&mut updates.stage) {
        Stage::Available { update, .. } => update,
        stage => {
            updates.stage = stage;
            return;
        }
    };
    let cancel = CancelToken::default();
    updates.stage = Stage::Downloading {
        update: update.clone(),
        percent: 0,
        cancel: cancel.clone(),
    };
    log("download", "started");
    in_background("app-update-download", UpdateEvent::Downloaded, move || {
        let fetcher = HttpFetcher::new("update")
            .map_err(|error| error.to_string())?
            .cancelled_by(cancel);
        let mut shown = 0;
        let result = update.download(&folder(), &fetcher, &mut |progress| {
            let percent = progress.bytes_received * 100 / progress.total_bytes.max(1);
            if percent != shown {
                shown = percent;
                dispatch_runtime_event(RuntimeEvent::Update(UpdateEvent::Progress(
                    percent.min(100) as u8,
                )));
            }
        });
        match result {
            Ok(installer) => Ok(Some(installer)),
            Err(ModelInstallError::Cancelled) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    });
}

/// Starts the downloaded installer. The program ends when it runs.
fn install(state: &Rc<RefCell<AppState>>, busy_elsewhere: bool) {
    let app = &mut *state.borrow_mut();
    let busy = busy_elsewhere
        || app.speech_worker_is_in_use()
        || !app.pending_translations.is_empty()
        || !app.removing_models.is_empty();
    let (update, installer) = match std::mem::take(&mut app.updates.stage) {
        Stage::Ready {
            update, installer, ..
        } if busy => {
            app.updates.stage = Stage::Ready {
                update,
                installer,
                problem: Some(UiText::UpdateWaitsForWork),
            };
            return;
        }
        Stage::Ready {
            update, installer, ..
        } => (update, installer),
        stage => {
            app.updates.stage = stage;
            return;
        }
    };
    app.updates.stage = Stage::Starting {
        update: update.clone(),
    };
    in_background("app-update-install", UpdateEvent::Started, move || {
        update
            .verify(&installer)
            .map_err(|error| error.to_string())?;
        // Setup shows its progress, keeps every choice of the first
        // installation, waits for this program to end and opens the new one.
        let mut setup = Command::new(&installer);
        setup.args(["/SILENT", "/NORESTART", "/RELAUNCH=1"]);
        if let Some(folder) = installed_folder() {
            // It replaces this copy, wherever that one stands.
            let mut into = std::ffi::OsString::from("/DIR=");
            into.push(folder);
            setup.arg(into);
        }
        setup.spawn().map(drop).map_err(|error| error.to_string())
    });
}

pub(crate) fn handle(
    event: UpdateEvent,
    settings: &slint::Weak<SettingsWindow>,
    tray: &slint::Weak<AppTray>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
    busy_elsewhere: bool,
) {
    match &event {
        UpdateEvent::InstallAsked => {
            install(state, busy_elsewhere);
            sync(settings, tray, state);
            return;
        }
        UpdateEvent::Checked(Ok(update)) => {
            let version = update.as_ref().map_or("none", |update| &update.version);
            log("check", &format!("ok newer={version}"));
        }
        UpdateEvent::Checked(Err(error)) => log("check", &format!("failed error={error}")),
        UpdateEvent::Progress(_) => {}
        UpdateEvent::Downloaded(Ok(Some(_))) => log("download", "ok"),
        UpdateEvent::Downloaded(Ok(None)) => log("download", "cancelled"),
        UpdateEvent::Downloaded(Err(error)) => log("download", &format!("failed error={error}")),
        UpdateEvent::Started(Err(error)) => log("install", &format!("failed error={error}")),
        UpdateEvent::Started(Ok(())) => {
            log("install", "started");
            workers.shutdown();
            let _ = slint::quit_event_loop();
            return;
        }
    }
    state.borrow_mut().updates.apply(event);
    sync(settings, tray, state);
}

/// Keep this alive with the settings window.
pub(crate) struct UpdateTimers {
    _first: Timer,
    _later: Timer,
}

pub(crate) fn install_page(
    settings: &SettingsWindow,
    tray: &AppTray,
    state: &Rc<RefCell<AppState>>,
) -> Option<UpdateTimers> {
    let supported = supported();
    settings.set_updates_supported(supported);
    if !supported {
        return None;
    }
    let (settings_weak, tray_weak) = (settings.as_weak(), tray.as_weak());
    sync(&settings_weak, &tray_weak, state);
    {
        let (settings, tray, state) = (settings_weak.clone(), tray_weak.clone(), Rc::clone(state));
        settings_weak
            .unwrap()
            .on_set_update_automatic(move |automatic| {
                state.borrow_mut().check_for_updates = automatic;
                let _ = save_settings(&state.borrow());
                sync(&settings, &tray, &state);
            });
    }
    {
        let (settings, tray, state) = (settings_weak.clone(), tray_weak.clone(), Rc::clone(state));
        settings_weak.unwrap().on_update_action(move |action| {
            match action.as_str() {
                "check" => check(Asked::ByUser, &state),
                "download" => download(&state),
                "cancel" => {
                    if let Stage::Downloading { cancel, .. } = &state.borrow().updates.stage {
                        cancel.cancel();
                    }
                }
                // The answer depends on work that this page does not know.
                "install" => {
                    dispatch_runtime_event(RuntimeEvent::Update(UpdateEvent::InstallAsked));
                }
                "notes" => open_notes(&state),
                _ => {}
            }
            sync(&settings, &tray, &state);
        });
    }
    {
        let settings = settings_weak.clone();
        tray.on_open_update(move || {
            if let Some(settings) = settings.upgrade() {
                settings.set_active_page(ABOUT_PAGE);
                let _ = crate::settings_view::present_settings_window(&settings);
            }
        });
    }
    // A program started from the build folder never asks by itself.
    if cfg!(debug_assertions) {
        return None;
    }
    // Also when the daily check is off. Setup may still hold its file open; then
    // the next start or check removes it.
    let _ = thread::Builder::new()
        .name("app-update-cleanup".to_owned())
        .spawn(|| remove_used_updates(&folder(), env!("CARGO_PKG_VERSION")));
    let look_at_clock = {
        let state = Rc::clone(state);
        move || {
            let due = {
                let app = state.borrow();
                app.check_for_updates && app.updates.check_is_due(SystemTime::now())
            };
            if due {
                check(Asked::ByClock, &state);
                sync(&settings_weak, &tray_weak, &state);
            }
        }
    };
    let (first, later) = (Timer::default(), Timer::default());
    first.start(
        TimerMode::SingleShot,
        FIRST_CHECK_AFTER,
        look_at_clock.clone(),
    );
    later.start(TimerMode::Repeated, LOOK_AT_CLOCK_EVERY, look_at_clock);
    Some(UpdateTimers {
        _first: first,
        _later: later,
    })
}

fn open_notes(state: &Rc<RefCell<AppState>>) {
    let url = match &state.borrow().updates.stage {
        Stage::Available { update, .. }
        | Stage::Downloading { update, .. }
        | Stage::Ready { update, .. } => update.notes_url(),
        _ => return,
    };
    if let Err(error) = rust_platform_windows::open_https_url(&url) {
        log("notes", &format!("failed error={error}"));
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use rust_model_manager::{AppUpdate, CancelToken};

    use super::{Asked, CHECK_EVERY, Stage, UpdateEvent, Updates};
    use crate::localization::UiText;

    fn known() -> Updates {
        let mut updates = Updates {
            checking: Some(Asked::ByClock),
            ..Updates::default()
        };
        updates.apply(UpdateEvent::Checked(Ok(Some(AppUpdate::example("9.9.9")))));
        updates
    }

    #[test]
    fn only_the_user_hears_about_a_failed_check() {
        let mut updates = Updates {
            checking: Some(Asked::ByClock),
            ..Updates::default()
        };
        updates.apply(UpdateEvent::Checked(Err("offline".into())));
        assert!(matches!(updates.stage, Stage::Idle));
        updates.checking = Some(Asked::ByUser);
        updates.apply(UpdateEvent::Checked(Err("offline".into())));
        assert!(matches!(updates.stage, Stage::CheckFailed));

        // A version that is known already does not get lost either.
        let mut updates = known();
        updates.checking = Some(Asked::ByClock);
        updates.apply(UpdateEvent::Checked(Err("offline".into())));
        assert!(updates.is_known());
        assert!(updates.checking.is_none());
    }

    #[test]
    fn a_check_never_interrupts_a_download() {
        let mut updates = known();
        let Stage::Available { update, .. } = std::mem::take(&mut updates.stage) else {
            panic!("the update is available");
        };
        updates.stage = Stage::Downloading {
            update,
            percent: 40,
            cancel: CancelToken::default(),
        };
        assert!(!updates.check_is_due(SystemTime::now()));
        updates.apply(UpdateEvent::Checked(Ok(None)));
        updates.apply(UpdateEvent::Progress(41));
        assert!(matches!(
            updates.stage,
            Stage::Downloading { percent: 41, .. }
        ));
        updates.apply(UpdateEvent::Downloaded(Ok(None)));
        assert!(matches!(
            updates.stage,
            Stage::Available { problem: None, .. }
        ));
    }

    #[test]
    fn only_a_newer_version_replaces_the_installer_that_is_ready() {
        let mut updates = known();
        updates.stage = Stage::Ready {
            update: AppUpdate::example("9.9.9"),
            installer: "setup.exe".into(),
            problem: None,
        };
        assert!(updates.check_is_due(SystemTime::now() + CHECK_EVERY * 2));
        for answer in [Ok(None), Err("offline".into()), Ok(Some("9.9.9"))] {
            updates.apply(UpdateEvent::Checked(
                answer.map(|version: Option<&str>| version.map(AppUpdate::example)),
            ));
            assert!(matches!(updates.stage, Stage::Ready { .. }));
        }
        updates.apply(UpdateEvent::Checked(Ok(Some(AppUpdate::example("9.9.10")))));
        assert!(matches!(
            &updates.stage,
            Stage::Available { update, .. } if update.version == "9.9.10"
        ));
    }

    #[test]
    fn an_installer_that_does_not_start_is_downloaded_again() {
        let mut updates = known();
        updates.stage = Stage::Starting {
            update: AppUpdate::example("9.9.9"),
        };
        updates.apply(UpdateEvent::Started(Err("changed".into())));
        assert!(matches!(
            updates.stage,
            Stage::Available {
                problem: Some(UiText::UpdateInstallFailed),
                ..
            }
        ));
    }

    #[test]
    fn a_check_is_due_once_a_day() {
        let now = SystemTime::now();
        let mut updates = Updates::default();
        assert!(updates.check_is_due(now));
        updates.last_check = Some(now);
        assert!(!updates.check_is_due(now + CHECK_EVERY - Duration::from_secs(1)));
        assert!(updates.check_is_due(now + CHECK_EVERY));
        assert!(updates.check_is_due(now - Duration::from_secs(60)));
        updates.checking = Some(Asked::ByUser);
        assert!(!updates.check_is_due(now + CHECK_EVERY));
    }
}
