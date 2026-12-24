//! The Files page: a recording or a video becomes text.

use std::{
    cell::RefCell,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use rust_app_core::file_transcript::{plain_text, subtitles};
use rust_protocol::{
    FileSegment, FileTranscriptionFailure, InputHostCommand, RequestId, SpeechWorkerCommand,
};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    AppState, FileTranscriptRow, RuntimeEvent, SettingsWindow, Workers, dispatch_runtime_event,
    localization::UiText, slint_window_handle, state_message, state_text,
};

const MEDIA_PATTERNS: &str = "*.mp3;*.m4a;*.m4b;*.aac;*.wav;*.wma;*.flac;*.ogg;*.oga;*.opus;*.amr;\
                              *.mp4;*.m4v;*.mov;*.mkv;*.webm;*.avi;*.wmv;*.3gp";

/// Longer than any model needs for one passage on a slow processor. The user can
/// cancel at any time before that.
const SILENT_FOR: Duration = Duration::from_secs(30 * 60);
/// The check runs every few seconds. After a longer pause the computer slept.
const SLEPT_FOR: Duration = Duration::from_secs(30);
/// The process looks at the wish to stop between two steps of the model. Loading
/// the model from a slow disk is one step.
const CANCEL_TAKES: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    Plain(UiText),
    Problem(UiText),
    /// The file could be heard only up to this time.
    StoppedAt(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogResult {
    Saved,
    NotSaved,
    /// Windows could not show the dialog.
    Failed,
}

struct Job {
    request_id: RequestId,
    path: PathBuf,
    position_ms: u64,
    duration_ms: Option<u64>,
    /// When the process last said how far it is.
    heard_from: Instant,
    cancelled: Option<Instant>,
}

/// What the page shows. The text of a file is kept until the next one is ready.
#[derive(Default)]
pub(crate) struct Files {
    job: Option<Job>,
    path: Option<PathBuf>,
    duration_ms: u64,
    segments: Vec<FileSegment>,
    note: Option<Note>,
    /// The file that `note` is about, when the page shows the text of another.
    note_file: Option<String>,
    copying: Option<RequestId>,
    checked_at: Option<Instant>,
}

fn name_of(path: &Path) -> String {
    let name = path.file_name();
    name.map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

impl Files {
    pub(crate) const fn is_active(&self) -> bool {
        self.job.is_some()
    }

    fn begin(&mut self, request_id: RequestId, path: PathBuf) {
        self.set_note(None);
        self.job = Some(Job {
            request_id,
            path,
            position_ms: 0,
            duration_ms: None,
            heard_from: Instant::now(),
            cancelled: None,
        });
    }

    fn set_note(&mut self, note: Option<Note>) {
        self.note = note;
        self.note_file = None;
    }

    /// Takes the job away if it is the one that `request_id` names.
    fn take(&mut self, request_id: RequestId) -> Option<Job> {
        self.job.take_if(|job| job.request_id == request_id)
    }

    /// Ends a job without a text. The text of the file before comes back.
    fn give_up(&mut self, job: Job, note: Option<Note>) {
        self.set_note(note);
        if note.is_none() {
            return;
        }
        if self.segments.is_empty() {
            self.path = Some(job.path);
            self.duration_ms = 0;
        } else {
            self.note_file = Some(name_of(&job.path));
        }
    }

    /// The process that worked on the file is gone.
    pub(crate) fn worker_lost(&mut self) {
        if let Some(job) = self.job.take() {
            let note = job
                .cancelled
                .is_none()
                .then_some(Note::Problem(UiText::FileFailed));
            self.give_up(job, note);
        }
    }

    /// Whether the process neither goes on nor stops. A dictation has priority,
    /// so the time of one does not count, nor does the sleep of the computer.
    pub(crate) fn is_stalled(&mut self, now: Instant, dictating: bool) -> bool {
        let slept = self
            .checked_at
            .replace(now)
            .is_some_and(|before| now.saturating_duration_since(before) >= SLEPT_FOR);
        let Some(job) = &mut self.job else {
            return false;
        };
        if dictating || slept {
            job.heard_from = now;
            job.cancelled = job.cancelled.map(|_| now);
            return false;
        }
        now.saturating_duration_since(job.heard_from) >= SILENT_FOR
            || job
                .cancelled
                .is_some_and(|since| now.saturating_duration_since(since) >= CANCEL_TAKES)
    }

    fn file_name(&self) -> String {
        let path = self.job.as_ref().map(|job| &job.path);
        path.or(self.path.as_ref())
            .map_or_else(String::new, |path| name_of(path))
    }

    fn suggested_name(&self, extension: &str) -> String {
        let stem = self.path.as_deref().and_then(Path::file_stem);
        let stem = stem.map_or_else(|| "SayFlex".into(), |stem| stem.to_string_lossy());
        format!("{stem}.{extension}")
    }

    fn progress(&self) -> (f32, String) {
        match &self.job {
            Some(Job {
                position_ms,
                duration_ms: Some(duration_ms),
                ..
            }) => (
                (*position_ms as f32 / (*duration_ms).max(1) as f32).min(1.0),
                format!("{} / {}", clock(*position_ms), clock(*duration_ms)),
            ),
            Some(job) if job.position_ms > 0 => (-1.0, clock(job.position_ms)),
            Some(_) => (-1.0, String::new()),
            None if self.duration_ms > 0 => (1.0, clock(self.duration_ms)),
            None => (0.0, String::new()),
        }
    }
}

fn clock(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    let (hours, minutes, seconds) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub(crate) fn rows(segments: &[FileSegment]) -> ModelRc<FileTranscriptRow> {
    ModelRc::new(VecModel::from(
        segments
            .iter()
            .filter(|segment| !segment.text.trim().is_empty())
            .map(|segment| FileTranscriptRow {
                time: clock(segment.start_ms).into(),
                text: segment.text.trim().into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Everything except the rows, which can be many and change once per file.
fn sync_state(settings: &SettingsWindow, state: &Rc<RefCell<AppState>>) {
    let app = state.borrow();
    let (progress, progress_text) = app.files.progress();
    settings.set_file_name(app.files.file_name().into());
    settings.set_file_running(app.files.is_active());
    settings.set_file_progress(progress);
    settings.set_file_progress_text(progress_text.into());
    let (note, note_file) = (app.files.note, app.files.note_file.clone());
    drop(app);
    settings.set_file_note_problem(matches!(note, Some(Note::Problem(_) | Note::StoppedAt(_))));
    let message = match note {
        Some(Note::Plain(message) | Note::Problem(message)) => {
            state_text(state, message).to_owned()
        }
        Some(Note::StoppedAt(position_ms)) => state_message(
            state,
            UiText::FileStoppedEarly,
            &[("time", &clock(position_ms))],
        ),
        None => String::new(),
    };
    settings.set_file_note(match note_file {
        Some(name) => format!("{name}: {message}").into(),
        None => message.into(),
    });
}

pub(crate) fn sync(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    if let Some(settings) = settings.upgrade() {
        sync_state(&settings, state);
    }
}

/// Also the rows. While a file runs, the text of the one before is out of sight:
/// it would stand below the wrong name.
pub(crate) fn sync_all(settings: &slint::Weak<SettingsWindow>, state: &Rc<RefCell<AppState>>) {
    if let Some(settings) = settings.upgrade() {
        settings.set_file_rows(match &state.borrow().files {
            files if files.is_active() => rows(&[]),
            files => rows(&files.segments),
        });
        settings.set_files_scroll_y(0.0);
        sync_state(&settings, state);
    }
}

pub(crate) fn install(
    settings: &SettingsWindow,
    state: &Rc<RefCell<AppState>>,
    workers: &Rc<Workers>,
) {
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_choose_file(move || {
            let Some(settings) = settings_weak.upgrade() else {
                return;
            };
            let opened = rust_platform_windows::open_file_dialog(
                slint_window_handle(settings.window()),
                state_text(&state, UiText::ChooseMediaFile),
                &[
                    (state_text(&state, UiText::MediaFiles), MEDIA_PATTERNS),
                    (state_text(&state, UiText::AllFiles), "*.*"),
                ],
                |choice| {
                    if let Some(path) = chosen("open", choice) {
                        dispatch_runtime_event(RuntimeEvent::MediaFileChosen(path));
                    }
                },
            );
            if let Err(error) = opened {
                not_opened("open", &error);
            }
        });
    }
    {
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_cancel_file(move || {
            let request_id = state.borrow_mut().files.job.as_mut().map(|job| {
                job.cancelled.get_or_insert_with(Instant::now);
                job.request_id
            });
            if let Some(request_id) = request_id {
                let _ = workers
                    .speech
                    .send(&SpeechWorkerCommand::CancelFileTranscription { request_id });
            }
        });
    }
    {
        let state = Rc::clone(state);
        let workers = Rc::clone(workers);
        settings.on_copy_file_text(move || {
            let request_id = RequestId::new();
            let text = plain_text(&state.borrow().files.segments);
            state.borrow_mut().files.copying = Some(request_id);
            let _ = workers
                .input
                .send(&InputHostCommand::CopyText { request_id, text });
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_save_file_text(move || {
            let text = plain_text(&state.borrow().files.segments);
            save(&settings_weak, &state, "txt", UiText::TextFiles, text);
        });
    }
    {
        let settings_weak = settings.as_weak();
        let state = Rc::clone(state);
        settings.on_save_file_subtitles(move || {
            let text = subtitles(&state.borrow().files.segments);
            save(&settings_weak, &state, "srt", UiText::SubtitleFiles, text);
        });
    }
}

fn save(
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    extension: &'static str,
    kind: UiText,
    text: String,
) {
    let Some(settings) = settings.upgrade() else {
        return;
    };
    let suggested_name = state.borrow().files.suggested_name(extension);
    let opened = rust_platform_windows::save_file_dialog(
        slint_window_handle(settings.window()),
        &suggested_name,
        (state_text(state, kind), extension),
        // Still on the thread of the dialog: a slow disk does not stop the window.
        move |choice| {
            if let Some(path) = chosen("save", choice) {
                let result = match write(&path, &text) {
                    Ok(()) => DialogResult::Saved,
                    Err(error) => {
                        report("write", &error);
                        DialogResult::NotSaved
                    }
                };
                dispatch_runtime_event(RuntimeEvent::FileDialog(result));
            }
        },
    );
    if let Err(error) = opened {
        not_opened("save", &error);
    }
}

fn chosen(dialog: &str, choice: io::Result<Option<PathBuf>>) -> Option<PathBuf> {
    match choice {
        Ok(path) => path,
        Err(error) => {
            not_opened(dialog, &error);
            None
        }
    }
}

fn not_opened(dialog: &str, error: &io::Error) {
    report(dialog, error);
    // Another dialog of this window is open, so the user sees one already.
    if error.kind() != io::ErrorKind::ResourceBusy {
        dispatch_runtime_event(RuntimeEvent::FileDialog(DialogResult::Failed));
    }
}

/// Writes beside the target first: a full disk or a crash must not leave half
/// a file in place of the user's old one.
fn write(path: &Path, text: &str) -> io::Result<()> {
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(".{}.tmp", std::process::id()));
    let beside = PathBuf::from(beside);
    let written = std::fs::write(&beside, text).and_then(|()| std::fs::rename(&beside, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    match written {
        // Some folders allow this file to change but no new one beside it.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => std::fs::write(path, text),
        written => written,
    }
}

/// Without the path: file names say a lot about their owner.
fn report(action: &str, error: &io::Error) {
    rust_app_core::diagnostics::log_line(&format!(
        "file_transcription action={action} result=failed error={error}"
    ));
}

pub(crate) fn start(
    path: PathBuf,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
    workers: &Workers,
) {
    if state.borrow().files.is_active() {
        return;
    }
    let request_id = RequestId::new();
    let command = SpeechWorkerCommand::TranscribeFile {
        request_id,
        path: path.to_string_lossy().into_owned(),
    };
    state.borrow_mut().files.begin(request_id, path);
    if let Err(error) = workers.speech.send(&command) {
        rust_app_core::diagnostics::log_line(&format!(
            "file_transcription request={request_id} result=failed stage=send error={error}"
        ));
        state.borrow_mut().files.worker_lost();
    }
    sync_all(settings, state);
}

pub(crate) fn dialog_ended(
    result: DialogResult,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    let note = match result {
        // The next file runs already. Its progress matters more.
        DialogResult::Saved if state.borrow().files.is_active() => return,
        DialogResult::Saved => Note::Plain(UiText::FileTextSaved),
        DialogResult::NotSaved => Note::Problem(UiText::FileTextNotSaved),
        DialogResult::Failed => Note::Problem(UiText::FileDialogFailed),
    };
    state.borrow_mut().files.set_note(Some(note));
    sync(settings, state);
}

/// Takes the answer to Copy. False when another page asked.
pub(crate) fn copied(
    request_id: RequestId,
    success: bool,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) -> bool {
    {
        let files = &mut state.borrow_mut().files;
        if files
            .copying
            .take_if(|asked| *asked == request_id)
            .is_none()
        {
            return false;
        }
        if !files.is_active() {
            files.set_note(Some(if success {
                Note::Plain(UiText::CopiedToClipboard)
            } else {
                Note::Problem(UiText::FileTextNotCopied)
            }));
        }
    }
    sync(settings, state);
    true
}

pub(crate) fn advanced(
    request_id: RequestId,
    position_ms: u64,
    duration_ms: Option<u64>,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    if let Some(job) = state
        .borrow_mut()
        .files
        .job
        .as_mut()
        .filter(|job| job.request_id == request_id)
    {
        job.position_ms = position_ms;
        job.duration_ms = duration_ms;
        job.heard_from = Instant::now();
    }
    sync(settings, state);
}

pub(crate) fn completed(
    request_id: RequestId,
    duration_ms: u64,
    complete: bool,
    segments: Vec<FileSegment>,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    {
        let files = &mut state.borrow_mut().files;
        let Some(job) = files.take(request_id) else {
            return;
        };
        files.set_note((!complete).then_some(Note::StoppedAt(duration_ms)));
        files.path = Some(job.path);
        files.duration_ms = duration_ms;
        files.segments = segments;
    }
    rust_app_core::diagnostics::log_line(&format!(
        "file_transcription request={request_id} result=completed complete={complete} audio_ms={duration_ms}"
    ));
    sync_all(settings, state);
}

pub(crate) fn failed(
    request_id: RequestId,
    failure: FileTranscriptionFailure,
    message: &str,
    settings: &slint::Weak<SettingsWindow>,
    state: &Rc<RefCell<AppState>>,
) {
    // While it loads there is no model either, but waiting is enough.
    let loading = {
        let app = state.borrow();
        app.local_speech_enabled()
            && !app.speech_ready
            && app
                .models
                .iter()
                .any(|model| model.catalog_id == app.selected_model_id && model.installed)
    };
    let note = match failure {
        FileTranscriptionFailure::Cancelled => None,
        FileTranscriptionFailure::NoModel if loading => Some(UiText::FileModelIsLoading),
        FileTranscriptionFailure::NoModel => Some(UiText::FileNeedsModel),
        FileTranscriptionFailure::Unreadable => Some(UiText::FileUnreadable),
        FileTranscriptionFailure::NoSound => Some(UiText::FileHasNoSound),
        FileTranscriptionFailure::NoSpeech => Some(UiText::FileHasNoSpeech),
        FileTranscriptionFailure::NoMediaFeatures => Some(UiText::FileNeedsMediaFeatures),
        FileTranscriptionFailure::Busy => Some(UiText::FileStillBusy),
        FileTranscriptionFailure::Failed => Some(UiText::FileFailed),
    };
    {
        let files = &mut state.borrow_mut().files;
        let Some(job) = files.take(request_id) else {
            return;
        };
        files.give_up(job, note.map(Note::Problem));
    }
    rust_app_core::diagnostics::log_line(&format!(
        "file_transcription request={request_id} result=failed failure={failure:?} detail={message}"
    ));
    sync_all(settings, state);
}

#[cfg(test)]
mod tests {
    use super::{CANCEL_TAKES, Files, Note, SILENT_FOR, clock, write};
    use crate::localization::UiText;
    use rust_protocol::{FileSegment, RequestId};
    use std::time::{Duration, Instant};

    const FAILED: Option<Note> = Some(Note::Problem(UiText::FileFailed));

    fn with_text(name: &str) -> Files {
        Files {
            path: Some(name.into()),
            duration_ms: 4_000,
            segments: vec![FileSegment {
                start_ms: 0,
                end_ms: 4_000,
                text: "Hello.".to_owned(),
            }],
            ..Files::default()
        }
    }

    #[test]
    fn a_late_answer_does_not_end_the_next_file() {
        let (first, second) = (RequestId::new(), RequestId::new());
        let mut files = Files::default();
        files.begin(first, "C:/a/first.mp3".into());
        assert!(files.take(first).is_some());
        files.begin(second, "C:/a/second.final.mp4".into());
        assert!(files.take(first).is_none());
        assert!(files.is_active());
        assert_eq!(files.file_name(), "second.final.mp4");
        files.worker_lost();
        assert!(!files.is_active());
        assert_eq!(files.note, FAILED);
        assert_eq!(files.file_name(), "second.final.mp4");
        assert_eq!(files.suggested_name("srt"), "second.final.srt");
    }

    #[test]
    fn a_failed_file_brings_the_text_of_the_one_before_back() {
        let mut files = with_text("C:/a/good.mp3");
        files.begin(RequestId::new(), "C:/a/broken.mp3".into());
        assert_eq!(files.file_name(), "broken.mp3");
        files.worker_lost();
        assert_eq!(files.file_name(), "good.mp3");
        assert_eq!(files.note_file.as_deref(), Some("broken.mp3"));
        assert_eq!(files.segments.len(), 1);
        assert_eq!(files.progress().1, "0:04");
    }

    #[test]
    fn a_lost_process_changes_nothing_without_a_running_file() {
        let mut files = Files::default();
        files.worker_lost();
        assert_eq!(files.note, None);
    }

    #[test]
    fn a_silent_process_is_noticed_but_a_dictation_is_not_its_fault() {
        let mut files = Files::default();
        let start = Instant::now();
        assert!(!files.is_stalled(start + SILENT_FOR, false));
        files.begin(RequestId::new(), "talk.mp3".into());
        // The check of every few seconds, until `to`.
        let stalls = |files: &mut Files, from: Instant, to: Instant, dictating| {
            let tick = Duration::from_secs(5);
            let mut now = from;
            std::iter::from_fn(|| {
                now += tick;
                (now <= to).then(|| files.is_stalled(now, dictating))
            })
            .any(|stalled| stalled)
        };
        let almost = start + SILENT_FOR - Duration::from_secs(10);
        assert!(!stalls(&mut files, start, almost, false));
        // A night of sleep is not the fault of the process either.
        let later = start + SILENT_FOR * 20;
        assert!(!files.is_stalled(later, false));
        let dictated = later + SILENT_FOR * 2;
        assert!(!stalls(&mut files, later, dictated, true));
        assert!(!stalls(
            &mut files,
            dictated,
            dictated + SILENT_FOR / 2,
            false
        ));
        assert!(stalls(
            &mut files,
            dictated + SILENT_FOR / 2,
            dictated + SILENT_FOR * 2,
            false
        ));
        let later = dictated + SILENT_FOR * 2;
        files.is_stalled(later, true);
        files.job.as_mut().unwrap().cancelled = Some(later);
        assert!(stalls(&mut files, later, later + CANCEL_TAKES, false));
        // The user wanted it to end, so nothing went wrong.
        files.worker_lost();
        assert_eq!(files.note, None);
    }

    #[test]
    fn a_saved_text_replaces_the_old_file_and_leaves_nothing_beside_it() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("talk.txt");
        write(&path, "one").unwrap();
        write(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        assert!(write(&folder.path().join("missing/talk.txt"), "x").is_err());
    }

    #[test]
    fn progress_is_shown_with_and_without_a_known_length() {
        let mut files = Files::default();
        files.begin(RequestId::new(), "talk.webm".into());
        assert_eq!(files.progress(), (-1.0, String::new()));
        files.job.as_mut().unwrap().position_ms = 30_000;
        assert_eq!(files.progress(), (-1.0, "0:30".into()));
        files.job.as_mut().unwrap().duration_ms = Some(3_660_000);
        assert_eq!(files.progress().1, "0:30 / 1:01:00");
        assert_eq!(clock(59_999), "0:59");
    }
}
