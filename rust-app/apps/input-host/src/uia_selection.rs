use std::{
    sync::{
        OnceLock,
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use rust_protocol::{ScreenRect, TargetSnapshot, UiaFocusSnapshot};
use sha2::{Digest, Sha256};
use thiserror::Error;
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        System::Ole::{
            SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElemsize,
            SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
        },
        UI::Accessibility::{
            CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationTextEditPattern,
            IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationTextRange,
            IUIAutomationTreeWalker, IUIAutomationValuePattern, TextPatternRangeEndpoint,
            TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
            UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID, UIA_CheckBoxControlTypeId,
            UIA_DocumentControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
            UIA_MenuItemControlTypeId, UIA_PaneControlTypeId, UIA_RadioButtonControlTypeId,
            UIA_TextControlTypeId, UIA_TextEditPatternId, UIA_TextPattern2Id, UIA_TextPatternId,
            UIA_ValuePatternId, UIA_WindowControlTypeId,
        },
    },
    core::{BSTR, Interface},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo};

use crate::inject;

const MAX_SELECTION_CHARACTERS: i32 = 1_048_576;
const MAX_PARENT_DEPTH: usize = 12;
const MAX_RUNTIME_ID_LENGTH: usize = 64;
/// Spaces and line ends that may stand between a dictation and the caret.
const MAX_GAP_BEFORE_CARET: i32 = 64;
const CONNECTION_TIMEOUT_MS: u32 = 120;
const TRANSACTION_TIMEOUT_MS: u32 = 220;
const ACTOR_RESPONSE_TIMEOUT: Duration = Duration::from_millis(450);
const FOCUS_PROBE_FRESHNESS: Duration = Duration::from_millis(150);
const FOCUS_SETTLE_POLL: Duration = Duration::from_millis(10);

static ACTOR: OnceLock<Result<UiAutomationActor, String>> = OnceLock::new();
static TEXT_ACTOR: OnceLock<Result<TextAutomationActor, String>> = OnceLock::new();

#[derive(Debug, PartialEq, Eq)]
pub enum SelectionOutcome {
    Text {
        text: String,
        selection_rect: Option<ScreenRect>,
    },
    Unavailable,
    Protected,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FocusedTextObservation {
    pub runtime_id: Option<Vec<i32>>,
    pub text: Option<String>,
    pub known_non_editable: bool,
    pub windows_terminal_input: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FocusedTextOutcome {
    Observed(FocusedTextObservation),
    Unavailable,
    Protected,
    TargetChanged,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SelectionError {
    #[error("UI Automation actor is unavailable: {0}")]
    ActorUnavailable(String),
    #[error("UI Automation request exceeded its latency budget")]
    Timeout,
    #[error("UI Automation initialization failed: {0}")]
    Initialize(String),
    #[error("UI Automation call `{operation}` failed with HRESULT {code:#010x}")]
    Automation { operation: &'static str, code: i32 },
}

pub fn prewarm() -> Result<(), SelectionError> {
    let actor = ACTOR.get_or_init(UiAutomationActor::start);
    match actor {
        Ok(_) => Ok(()),
        Err(error) => Err(SelectionError::ActorUnavailable(error.clone())),
    }
}

pub fn begin_selected_text(target: TargetSnapshot) -> Result<PendingSelection, SelectionError> {
    let actor = ACTOR.get_or_init(UiAutomationActor::start);
    match actor {
        Ok(actor) => actor.begin(target, None),
        Err(error) => Err(SelectionError::ActorUnavailable(error.clone())),
    }
}

/// Selects the last place in the focused editable field that holds exactly
/// `text`. The answer is the selection afterwards. An empty text means that the
/// field was searched and does not hold it.
pub fn begin_selecting_text(
    target: TargetSnapshot,
    text: String,
) -> Result<PendingSelection, SelectionError> {
    let actor = ACTOR.get_or_init(UiAutomationActor::start);
    match actor {
        Ok(actor) => actor.begin(target, Some(text)),
        Err(error) => Err(SelectionError::ActorUnavailable(error.clone())),
    }
}

/// Reads the focused editable element through UI Automation without changing
/// focus or selection. It is used only as an observation channel for delivery
/// verification; it never performs insertion itself.
pub fn focused_text(target: TargetSnapshot) -> Result<FocusedTextOutcome, SelectionError> {
    observe_focus(target, TextRequestKind::FullText)
}

pub(crate) fn focused_identity(
    target: TargetSnapshot,
) -> Result<FocusedTextOutcome, SelectionError> {
    observe_focus(
        target,
        TextRequestKind::FocusProbe {
            deadline: Instant::now() + ACTOR_RESPONSE_TIMEOUT,
            check_editability: true,
        },
    )
}

fn observe_focus(
    target: TargetSnapshot,
    kind: TextRequestKind,
) -> Result<FocusedTextOutcome, SelectionError> {
    let actor = TEXT_ACTOR.get_or_init(TextAutomationActor::start);
    match actor {
        Ok(actor) => actor.observe(target, kind),
        Err(error) => Err(SelectionError::ActorUnavailable(error.clone())),
    }
}

pub(crate) fn prewarm_focus_probe() -> Result<(), SelectionError> {
    match TEXT_ACTOR.get_or_init(TextAutomationActor::start) {
        Ok(_) => Ok(()),
        Err(error) => Err(SelectionError::ActorUnavailable(error.clone())),
    }
}

pub(crate) struct PendingFocusProbe {
    response: Receiver<Result<FocusedTextOutcome, SelectionError>>,
}

impl PendingFocusProbe {
    pub(crate) fn try_finish(&self) -> Option<FocusedTextOutcome> {
        self.response.try_recv().ok()?.ok()
    }
}

pub(crate) fn begin_focus_probe(target: TargetSnapshot) -> Option<PendingFocusProbe> {
    // Hotkeys may submit probes, so initialization and provider calls belong
    // exclusively to the observer thread and its background prewarm.
    let actor = TEXT_ACTOR.get()?.as_ref().ok()?;
    let (response, receiver) = mpsc::channel();
    actor
        .requests
        .send(TextRequest {
            target,
            kind: TextRequestKind::FocusProbe {
                deadline: Instant::now() + FOCUS_PROBE_FRESHNESS,
                check_editability: false,
            },
            response,
        })
        .ok()?;
    Some(PendingFocusProbe { response: receiver })
}

pub(crate) fn focus_fingerprint(runtime_id: &[i32]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    for part in runtime_id.iter().take(MAX_RUNTIME_ID_LENGTH) {
        hasher.update(part.to_le_bytes());
    }
    let mut fingerprint = [0; 16];
    fingerprint.copy_from_slice(&hasher.finalize()[..16]);
    fingerprint
}

pub struct PendingSelection {
    response: Receiver<TimedSelectionResponse>,
    started: Instant,
    deadline: Instant,
}

impl PendingSelection {
    pub fn wait(self) -> TimedSelectionAttempt {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        let result = self
            .response
            .recv_timeout(remaining)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => SelectionError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => {
                    SelectionError::ActorUnavailable("UI Automation actor stopped".to_owned())
                }
            });
        match result {
            Ok(response) => TimedSelectionAttempt {
                elapsed_ms: response.elapsed_ms,
                result: response.result,
            },
            Err(error) => TimedSelectionAttempt {
                elapsed_ms: self
                    .started
                    .elapsed()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX),
                result: Err(error),
            },
        }
    }
}

pub struct TimedSelectionAttempt {
    pub elapsed_ms: u64,
    pub result: Result<SelectionOutcome, SelectionError>,
}

struct UiAutomationActor {
    requests: Sender<SelectionRequest>,
}

struct SelectionRequest {
    target: TargetSnapshot,
    /// Text to select first. `None` only reads the current selection.
    select: Option<String>,
    response: Sender<TimedSelectionResponse>,
}

struct TimedSelectionResponse {
    result: Result<SelectionOutcome, SelectionError>,
    elapsed_ms: u64,
}

struct TextAutomationActor {
    requests: Sender<TextRequest>,
}

struct TextRequest {
    target: TargetSnapshot,
    kind: TextRequestKind,
    response: Sender<Result<FocusedTextOutcome, SelectionError>>,
}

#[derive(Clone, Copy)]
enum TextRequestKind {
    FullText,
    FocusProbe {
        deadline: Instant,
        check_editability: bool,
    },
}

impl TextRequestKind {
    fn expired(self, now: Instant) -> bool {
        matches!(self, Self::FocusProbe { deadline, .. } if now >= deadline)
    }

    fn observe(
        self,
        client: &UiAutomationClient,
        target: TargetSnapshot,
    ) -> Result<FocusedTextOutcome, SelectionError> {
        match self {
            Self::FullText => client.focused_text(target, true, None),
            Self::FocusProbe {
                deadline,
                check_editability,
            } => client.focused_identity(target, (!check_editability).then_some(deadline)),
        }
    }
}

impl TextAutomationActor {
    fn start() -> Result<Self, String> {
        let (requests, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("uia-insertion-observer-mta".to_owned())
            .spawn(move || run_text_actor(receiver, ready_tx))
            .map_err(|error| error.to_string())?;
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|error| format!("UI Automation text actor did not initialize: {error}"))??;
        Ok(Self { requests })
    }

    fn observe(
        &self,
        target: TargetSnapshot,
        kind: TextRequestKind,
    ) -> Result<FocusedTextOutcome, SelectionError> {
        let (response, receiver) = mpsc::channel();
        self.requests
            .send(TextRequest {
                target,
                kind,
                response,
            })
            .map_err(|error| SelectionError::ActorUnavailable(error.to_string()))?;
        receiver
            .recv_timeout(ACTOR_RESPONSE_TIMEOUT)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => SelectionError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => {
                    SelectionError::ActorUnavailable("UI Automation text actor stopped".to_owned())
                }
            })?
    }
}

fn reconcile_focused_observation(
    observed: Result<FocusedTextOutcome, SelectionError>,
    protected_now: bool,
    focus_changed: bool,
    runtime_id: Option<Vec<i32>>,
) -> Result<FocusedTextOutcome, SelectionError> {
    if protected_now {
        return Ok(FocusedTextOutcome::Protected);
    }
    if focus_changed {
        return Ok(FocusedTextOutcome::TargetChanged);
    }
    match (observed, runtime_id) {
        (Ok(FocusedTextOutcome::Observed(mut observation)), runtime_id) => {
            if observation.windows_terminal_input && runtime_id.is_none() {
                observation.windows_terminal_input = false;
                observation.known_non_editable = true;
                observation.text = None;
            }
            observation.runtime_id = runtime_id;
            Ok(FocusedTextOutcome::Observed(observation))
        }
        // A provider can expose a stable element and fail to supply its text.
        // The text stays unverified, but callers can still compare identity.
        (Err(_), Some(runtime_id)) => Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
            runtime_id: Some(runtime_id),
            text: None,
            ..FocusedTextObservation::default()
        })),
        (observed, _) => observed,
    }
}

fn run_text_actor(receiver: Receiver<TextRequest>, ready: mpsc::SyncSender<Result<(), String>>) {
    let apartment = match ComApartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let mut client = match UiAutomationClient::new() {
        Ok(client) => {
            let _ = ready.send(Ok(()));
            Some(client)
        }
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };

    for request in receiver {
        if request.kind.expired(Instant::now()) {
            continue;
        }
        let current = match client.as_ref() {
            Some(client) => request.kind.observe(client, request.target),
            None => match UiAutomationClient::new() {
                Ok(new_client) => {
                    if request.kind.expired(Instant::now()) {
                        client = Some(new_client);
                        continue;
                    }
                    let result = request.kind.observe(&new_client, request.target);
                    client = Some(new_client);
                    result
                }
                Err(error) => Err(error),
            },
        };
        if current.is_err() {
            client = None;
        }
        if !request.kind.expired(Instant::now()) {
            let _ = request.response.send(current);
        }
    }
    drop(apartment);
}

impl UiAutomationActor {
    fn start() -> Result<Self, String> {
        let (requests, receiver) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("uia-selection-mta".to_owned())
            .spawn(move || run_actor(receiver, ready_tx))
            .map_err(|error| error.to_string())?;
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|error| format!("UI Automation actor did not initialize: {error}"))??;
        Ok(Self { requests })
    }

    fn begin(
        &self,
        target: TargetSnapshot,
        select: Option<String>,
    ) -> Result<PendingSelection, SelectionError> {
        let (response, receiver) = mpsc::channel();
        self.requests
            .send(SelectionRequest {
                target,
                select,
                response,
            })
            .map_err(|error| SelectionError::ActorUnavailable(error.to_string()))?;
        Ok(PendingSelection {
            response: receiver,
            started: Instant::now(),
            deadline: Instant::now() + ACTOR_RESPONSE_TIMEOUT,
        })
    }
}

fn run_actor(receiver: Receiver<SelectionRequest>, ready: mpsc::SyncSender<Result<(), String>>) {
    let apartment = match ComApartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };
    let mut client = match UiAutomationClient::new() {
        Ok(client) => {
            let _ = ready.send(Ok(()));
            Some(client)
        }
        Err(error) => {
            let _ = ready.send(Err(error.to_string()));
            return;
        }
    };

    for request in receiver {
        let started = Instant::now();
        let answer = |client: &UiAutomationClient| match &request.select {
            Some(text) => client.select_text(request.target, text),
            None => client.selected_text(request.target),
        };
        let current = match client.as_ref() {
            Some(client) => answer(client),
            None => match UiAutomationClient::new() {
                Ok(new_client) => {
                    let result = answer(&new_client);
                    client = Some(new_client);
                    result
                }
                Err(error) => Err(error),
            },
        };
        if current.is_err() {
            client = None;
        }
        let elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        crate::diagnostic_line(&format!(
            "uia_selection target_pid={} stage=provider elapsed_ms={elapsed_ms}",
            request.target.process_id
        ));
        let _ = request.response.send(TimedSelectionResponse {
            result: current,
            elapsed_ms,
        });
    }
    drop(apartment);
}

struct UiAutomationClient {
    automation: IUIAutomation2,
    walker: IUIAutomationTreeWalker,
}

impl UiAutomationClient {
    fn new() -> Result<Self, SelectionError> {
        // SAFETY: COM is initialized as MTA on this dedicated actor thread and
        // CUIAutomation8 is an in-process COM class with no aggregation.
        let automation: IUIAutomation2 =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
                .map_err(|error| automation_error("CoCreateInstance", error))?;
        // Bound provider calls so a broken accessibility implementation cannot
        // block selection capture or the global input service indefinitely.
        unsafe {
            automation
                .SetConnectionTimeout(CONNECTION_TIMEOUT_MS)
                .map_err(|error| automation_error("SetConnectionTimeout", error))?;
            automation
                .SetTransactionTimeout(TRANSACTION_TIMEOUT_MS)
                .map_err(|error| automation_error("SetTransactionTimeout", error))?;
            automation
                .SetAutoSetFocus(false)
                .map_err(|error| automation_error("SetAutoSetFocus", error))?;
        }
        // SAFETY: automation is a live COM interface owned by this MTA actor.
        let walker = unsafe { automation.ControlViewWalker() }
            .map_err(|error| automation_error("ControlViewWalker", error))?;
        Ok(Self { automation, walker })
    }

    fn select_text(
        &self,
        target: TargetSnapshot,
        text: &str,
    ) -> Result<SelectionOutcome, SelectionError> {
        for focused in focused_elements(&self.automation, target) {
            match unsafe { focused.CurrentIsPassword() } {
                Ok(value) if value.as_bool() => return Ok(SelectionOutcome::Protected),
                Ok(_) => {}
                Err(_) => continue,
            }
            // Only the field that has the focus is searched. Its parents hold
            // text that the user did not write.
            let (known_non_editable, terminal) = focus_editability(&focused, target);
            if known_non_editable || terminal {
                return Ok(SelectionOutcome::Unavailable);
            }
            let Some(pattern) = text_pattern(&focused) else {
                continue;
            };
            if !inject::is_foreground(target) {
                return Ok(SelectionOutcome::Unavailable);
            }
            let Some(found) = (unsafe { find_dictation(&pattern, text) }) else {
                return Ok(SelectionOutcome::Text {
                    text: String::new(),
                    selection_rect: None,
                });
            };
            unsafe { found.Select() }
                .map_err(|error| automation_error("TextRange.Select", error))?;
            let (text, selection_rect) = text_from_element(&focused)?.unwrap_or_default();
            return Ok(SelectionOutcome::Text {
                text,
                selection_rect,
            });
        }
        Ok(SelectionOutcome::Unavailable)
    }

    fn selected_text(&self, target: TargetSnapshot) -> Result<SelectionOutcome, SelectionError> {
        if !inject::is_foreground(target) {
            return Ok(SelectionOutcome::Unavailable);
        }

        let mut password_status_unknown = false;
        for focused in focused_elements(&self.automation, target) {
            // Only a positive password result blocks capture. Provider errors
            // mean that UIA is unavailable for this element; the explicit,
            // user-triggered clipboard path remains eligible as a fallback.
            match unsafe { focused.CurrentIsPassword() } {
                Ok(value) if value.as_bool() => return Ok(SelectionOutcome::Protected),
                Ok(_) => {}
                Err(_) => {
                    password_status_unknown = true;
                    continue;
                }
            }

            let mut current = Some(focused);
            for _ in 0..MAX_PARENT_DEPTH {
                let Some(element) = current.take() else {
                    break;
                };
                if let Some((text, selection_rect)) = text_from_element(&element)? {
                    if inject::is_foreground(target) {
                        return Ok(SelectionOutcome::Text {
                            text,
                            selection_rect,
                        });
                    }
                    return Ok(SelectionOutcome::Unavailable);
                }
                // SAFETY: element and walker are live COM interfaces. Failure
                // to navigate is equivalent to reaching the bounded root.
                current = unsafe { self.walker.GetParentElement(&element) }.ok();
            }
        }
        if password_status_unknown {
            crate::diagnostic_line(&format!(
                "uia_selection target_pid={} result=unavailable protection_status=unknown",
                target.process_id
            ));
        }
        Ok(SelectionOutcome::Unavailable)
    }

    fn focused_identity(
        &self,
        target: TargetSnapshot,
        recording_deadline: Option<Instant>,
    ) -> Result<FocusedTextOutcome, SelectionError> {
        if let Some(outcome) = probe_target_problem(target) {
            return Ok(outcome);
        }
        let observed = self.focused_text(target, false, recording_deadline);
        if matches!(observed, Ok(FocusedTextOutcome::Protected)) {
            return observed;
        }
        probe_target_problem(target).map_or(observed, Ok)
    }

    /// Reads the focused element, giving the application a moment to report the
    /// control itself.
    ///
    /// Chromium and Firefox build their accessibility tree only after the first
    /// query. Until then the whole window, or a page without a field, is named
    /// as focused. In a measurement Chrome replaced it with the text field
    /// within 20 ms on a small page and not within 6 s on a very large one.
    fn settled_focus(
        &self,
        target: TargetSnapshot,
        recording_deadline: Option<Instant>,
    ) -> (Option<IUIAutomationElement>, FocusKind) {
        let started = Instant::now();
        let until = recording_deadline.unwrap_or(started + FOCUS_PROBE_FRESHNESS);
        let identity_needed = recording_deadline.is_some()
            || matches!(target.uia_focus, Some(UiaFocusSnapshot::Element(_)));
        let mut first_kind = None;
        loop {
            let focused = unsafe { self.automation.GetFocusedElement() }.ok();
            let kind = focused.as_ref().map_or(FocusKind::Control, element_kind);
            let first_kind = *first_kind.get_or_insert(kind);
            if !kind.is_worth_waiting(identity_needed)
                || Instant::now() + FOCUS_SETTLE_POLL >= until
                || !inject::is_foreground(target)
            {
                if first_kind.is_worth_waiting(identity_needed) {
                    crate::diagnostic_line(&format!(
                        "uia_focus first={first_kind:?} settled={kind:?} waited_ms={}",
                        started.elapsed().as_millis()
                    ));
                }
                return (focused, kind);
            }
            thread::sleep(FOCUS_SETTLE_POLL);
        }
    }

    /// `recording_deadline` marks the probe taken at key press. It only needs an
    /// identity, while every other caller is about to insert and also asks
    /// whether the focused control accepts text.
    fn focused_text(
        &self,
        target: TargetSnapshot,
        include_text: bool,
        recording_deadline: Option<Instant>,
    ) -> Result<FocusedTextOutcome, SelectionError> {
        let (before, kind) = self.settled_focus(target, recording_deadline);
        // The window is no evidence about the control inside it.
        let check_editability = recording_deadline.is_none() && kind != FocusKind::Window;
        let mut observed =
            self.focused_text_current(target, before.as_ref(), include_text, check_editability);
        if matches!(observed, Ok(FocusedTextOutcome::Protected)) {
            return observed;
        }
        let after = unsafe { self.automation.GetFocusedElement() }.ok();
        let protected = after.as_ref().is_some_and(|element| {
            unsafe { element.CurrentIsPassword() }.is_ok_and(|value| value.as_bool())
        });
        let same_element = before
            .as_ref()
            .zip(after.as_ref())
            .and_then(|(before, after)| {
                unsafe { self.automation.CompareElements(before, after) }.ok()
            })
            .map(|same| same.as_bool());
        // Keep only an ID from a control that stayed focused for this observation.
        // A window or a page would not match the text field reported later.
        let is_control = kind == FocusKind::Control;
        let runtime_id = if !protected && is_control && same_element == Some(true) {
            after.as_ref().and_then(focused_runtime_id)
        } else {
            None
        };
        let changed = !inject::is_foreground(target) || (is_control && same_element == Some(false));
        if same_element != Some(true)
            && let Ok(FocusedTextOutcome::Observed(observation)) = &mut observed
        {
            observation.known_non_editable = false;
        }
        reconcile_focused_observation(observed, protected, changed, runtime_id)
    }

    fn focused_text_current(
        &self,
        target: TargetSnapshot,
        focused: Option<&IUIAutomationElement>,
        include_text: bool,
        check_editability: bool,
    ) -> Result<FocusedTextOutcome, SelectionError> {
        if !inject::is_foreground(target) {
            return Ok(FocusedTextOutcome::Unavailable);
        }

        let native_element = window_focused_element(&self.automation, target);
        if focused
            .into_iter()
            .chain(native_element.as_ref())
            .any(|element| {
                unsafe { element.CurrentIsPassword() }.is_ok_and(|value| value.as_bool())
            })
        {
            return Ok(FocusedTextOutcome::Protected);
        }
        // Only the captured focused element can supply text for its own RuntimeId.
        // A provider with text only on a parent leaves delivery unverified by UIA.
        let (known_non_editable, windows_terminal_input) = focused
            .filter(|_| check_editability)
            .map_or((false, false), |element| focus_editability(element, target));
        let text = if include_text && !known_non_editable {
            match focused.map(full_text_from_element).transpose() {
                Ok(text) => text.flatten(),
                // A failed read of the scrollback cannot revoke the focus witness.
                Err(_) if windows_terminal_input => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
            text,
            known_non_editable,
            windows_terminal_input,
            ..FocusedTextObservation::default()
        }))
    }
}

fn probe_target_problem(target: TargetSnapshot) -> Option<FocusedTextOutcome> {
    match crate::target::checked_text_focus(target) {
        Ok(_) => None,
        Err(inject::InjectionError::Protected) => Some(FocusedTextOutcome::Protected),
        Err(inject::InjectionError::TargetChanged) => Some(FocusedTextOutcome::TargetChanged),
        Err(_) => Some(FocusedTextOutcome::Unavailable),
    }
}

fn focused_runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    // GetRuntimeId returns an owned, one-dimensional SAFEARRAY of 32-bit integers.
    unsafe {
        let array = element.GetRuntimeId().ok()?;
        if array.is_null() {
            return None;
        }
        let result = (|| {
            if SafeArrayGetDim(array) != 1
                || SafeArrayGetElemsize(array) as usize != size_of::<i32>()
            {
                return None;
            }
            let lower = SafeArrayGetLBound(array, 1).ok()?;
            let upper = SafeArrayGetUBound(array, 1).ok()?;
            let length = usize::try_from(upper.checked_sub(lower)?.checked_add(1)?).ok()?;
            if !(1..=MAX_RUNTIME_ID_LENGTH).contains(&length) {
                return None;
            }
            let mut id = Vec::new();
            id.try_reserve_exact(length).ok()?;
            let mut data = std::ptr::null_mut();
            SafeArrayAccessData(array, &mut data).ok()?;
            if !data.is_null() {
                id.extend_from_slice(std::slice::from_raw_parts(data.cast::<i32>(), length));
            }
            let _ = SafeArrayUnaccessData(array);
            (!id.is_empty()).then_some(id)
        })();
        let _ = SafeArrayDestroy(array);
        result
    }
}

fn focused_elements(
    automation: &IUIAutomation2,
    target: TargetSnapshot,
) -> Vec<IUIAutomationElement> {
    let mut elements = Vec::with_capacity(2);
    // Foreground ownership is validated before and after extraction. Do not
    // reject a focused element merely because a multi-process application
    // exposes accessibility through a different provider process.
    if let Ok(element) = unsafe { automation.GetFocusedElement() } {
        elements.push(element);
    }

    elements.extend(window_focused_element(automation, target));
    elements
}

fn window_focused_element(
    automation: &IUIAutomation2,
    target: TargetSnapshot,
) -> Option<IUIAutomationElement> {
    let mut information = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: information has the required cbSize and target.thread_id was
    // captured from the foreground target window.
    if unsafe { GetGUIThreadInfo(target.thread_id, &mut information) } != 0
        && !information.hwndFocus.is_null()
    {
        unsafe { automation.ElementFromHandle(HWND(information.hwndFocus)) }.ok()
    } else {
        None
    }
}

fn text_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
    // Some providers expose only a derived text interface. Query each native
    // pattern object and let COM perform the interface conversion.
    unsafe { element.GetCurrentPattern(UIA_TextPatternId) }
        .and_then(|pattern| pattern.cast::<IUIAutomationTextPattern>())
        .or_else(|_| unsafe {
            element
                .GetCurrentPattern(UIA_TextPattern2Id)?
                .cast::<IUIAutomationTextPattern2>()?
                .cast::<IUIAutomationTextPattern>()
        })
        .or_else(|_| unsafe {
            element
                .GetCurrentPattern(UIA_TextEditPatternId)?
                .cast::<IUIAutomationTextEditPattern>()?
                .cast::<IUIAutomationTextPattern>()
        })
        .ok()
}

/// The text that ends at the caret, where dictated text goes, or else the only
/// one in the field. Several others could be any text of the user.
unsafe fn find_dictation(
    pattern: &IUIAutomationTextPattern,
    text: &str,
) -> Option<IUIAutomationTextRange> {
    const BORDER: i32 = 2;
    let wanted = BSTR::from(text);
    // A provider that finds nothing answers with a null range.
    let find = |range: &IUIAutomationTextRange, backward| unsafe {
        range.FindText(&wanted, backward, false).ok()
    };
    let between = |from: &IUIAutomationTextRange,
                   from_end: TextPatternRangeEndpoint,
                   to: &IUIAutomationTextRange,
                   to_end: TextPatternRangeEndpoint,
                   limit| unsafe {
        let gap = from.Clone().ok()?;
        gap.MoveEndpointByRange(TextPatternRangeEndpoint_Start, from, from_end)
            .ok()?;
        gap.MoveEndpointByRange(TextPatternRangeEndpoint_End, to, to_end)
            .ok()?;
        Some(gap.GetText(limit).ok()?.to_string())
    };
    let alone = |found: &IUIAutomationTextRange| unsafe {
        let border = |end, step: i32| {
            let side = found.Clone().ok()?;
            let (keep, moved) = if step < 0 {
                (TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start)
            } else {
                (TextPatternRangeEndpoint_Start, TextPatternRangeEndpoint_End)
            };
            side.MoveEndpointByRange(keep, found, end).ok()?;
            side.MoveEndpointByRange(moved, found, end).ok()?;
            side.MoveEndpointByUnit(moved, TextUnit_Character, step)
                .ok()?;
            Some(side.GetText(BORDER).ok()?.to_string())
        };
        let before = border(TextPatternRangeEndpoint_Start, -1);
        let after = border(TextPatternRangeEndpoint_End, 1);
        before.zip(after).is_some_and(|(before, after)| {
            inject::stands_alone(before.chars().next_back(), text, after.chars().next())
        })
    };
    let document = unsafe { pattern.DocumentRange().ok()? };
    let at_caret = || unsafe {
        let caret = pattern.GetSelection().ok()?.GetElement(0).ok()?;
        let before = document.Clone().ok()?;
        before
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                &caret,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        let found = find(&before, true)?;
        let rest = between(
            &found,
            TextPatternRangeEndpoint_End,
            &caret,
            TextPatternRangeEndpoint_Start,
            MAX_GAP_BEFORE_CARET + 1,
        )?;
        (rest.encode_utf16().count() <= MAX_GAP_BEFORE_CARET as usize
            && rest.chars().all(char::is_whitespace)
            && alone(&found))
        .then_some(found)
    };
    let only_one = || unsafe {
        let (first, last) = (find(&document, false)?, find(&document, true)?);
        let same = first
            .CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &last,
                TextPatternRangeEndpoint_Start,
            )
            .is_ok_and(|distance| distance == 0);
        (same && alone(&last)).then_some(last)
    };
    at_caret().or_else(only_one)
}

fn text_from_element(
    element: &IUIAutomationElement,
) -> Result<Option<(String, Option<ScreenRect>)>, SelectionError> {
    let Some(pattern) = text_pattern(element) else {
        return Ok(None);
    };
    let ranges = unsafe { pattern.GetSelection() }
        .map_err(|error| automation_error("GetSelection", error))?;
    let length =
        unsafe { ranges.Length() }.map_err(|error| automation_error("Selection.Length", error))?;
    if length <= 0 {
        return Ok(None);
    }

    let mut selections = Vec::with_capacity(length as usize);
    let mut selection_rect = None;
    for index in 0..length {
        let range = unsafe { ranges.GetElement(index) }
            .map_err(|error| automation_error("Selection.GetElement", error))?;
        let text: BSTR = unsafe { range.GetText(MAX_SELECTION_CHARACTERS) }
            .map_err(|error| automation_error("TextRange.GetText", error))?;
        let text = String::from_utf16_lossy(&text);
        if !text.is_empty() {
            selections.push(text);
            selection_rect = text_range_anchor(&range).or(selection_rect);
        }
    }
    if selections.is_empty() {
        Ok(None)
    } else {
        Ok(Some((selections.join("\n"), selection_rect)))
    }
}

/// Returns the last visible line of a selected range. UI Automation defines
/// the SAFEARRAY as groups of four doubles: left, top, width and height in
/// physical screen coordinates. The last line is the least likely to cover the
/// text the user has just read when the preview opens below it.
fn text_range_anchor(
    range: &windows::Win32::UI::Accessibility::IUIAutomationTextRange,
) -> Option<ScreenRect> {
    unsafe {
        let array = range.GetBoundingRectangles().ok()?;
        if array.is_null() {
            return None;
        }

        let result = (|| {
            let lower = SafeArrayGetLBound(array, 1).ok()?;
            let upper = SafeArrayGetUBound(array, 1).ok()?;
            let length = upper.checked_sub(lower)?.checked_add(1)? as usize;
            if length < 4 || !length.is_multiple_of(4) {
                return None;
            }
            let mut data = std::ptr::null_mut();
            SafeArrayAccessData(array, &mut data).ok()?;
            if data.is_null() {
                let _ = SafeArrayUnaccessData(array);
                return None;
            }
            let values = std::slice::from_raw_parts(data.cast::<f64>(), length);
            let rect = values.chunks_exact(4).rev().find_map(|value| {
                let (left, top, width, height) = (value[0], value[1], value[2], value[3]);
                if !left.is_finite()
                    || !top.is_finite()
                    || !width.is_finite()
                    || !height.is_finite()
                    || width <= 0.0
                    || height <= 0.0
                {
                    return None;
                }
                Some(ScreenRect {
                    left: left.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
                    top: top.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32,
                    right: (left + width)
                        .round()
                        .clamp(i32::MIN as f64, i32::MAX as f64) as i32,
                    bottom: (top + height)
                        .round()
                        .clamp(i32::MIN as f64, i32::MAX as f64) as i32,
                })
            });
            let _ = SafeArrayUnaccessData(array);
            rect
        })();
        let _ = SafeArrayDestroy(array);
        result
    }
}

/// How precisely an application named the focused element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusKind {
    Control,
    /// The window stands in for a control that is not known yet.
    Window,
    /// A page or document as a whole, with no text field reported inside it.
    ReadOnlyDocument,
}

impl FocusKind {
    /// Waiting costs time on every insertion into programs that never name a
    /// control, so it is limited to observations that would refuse the text.
    fn is_worth_waiting(self, identity_needed: bool) -> bool {
        match self {
            Self::Control => false,
            Self::Window => identity_needed,
            Self::ReadOnlyDocument => true,
        }
    }
}

fn element_kind(element: &IUIAutomationElement) -> FocusKind {
    focus_kind(
        unsafe { element.CurrentControlType() }.ok(),
        || value_is_read_only(element),
        || {
            unsafe { element.GetCurrentPattern(UIA_TextPatternId) }
                .and_then(|pattern| pattern.cast::<IUIAutomationTextPattern>())
                .is_ok()
        },
    )
}

fn focus_kind(
    control_type: Option<UIA_CONTROLTYPE_ID>,
    value_is_read_only: impl FnOnce() -> Option<bool>,
    has_text_pattern: impl FnOnce() -> bool,
) -> FocusKind {
    let Some(control_type) = control_type else {
        return FocusKind::Control;
    };
    if [UIA_PaneControlTypeId, UIA_WindowControlTypeId].contains(&control_type) {
        // A custom editor may use a generic role but still offers its text.
        if value_is_read_only() != Some(false) && !has_text_pattern() {
            return FocusKind::Window;
        }
    } else if control_type == UIA_DocumentControlTypeId && value_is_read_only() == Some(true) {
        return FocusKind::ReadOnlyDocument;
    }
    FocusKind::Control
}

fn value_is_read_only(element: &IUIAutomationElement) -> Option<bool> {
    unsafe { element.GetCurrentPattern(UIA_ValuePatternId) }
        .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>())
        .and_then(|pattern| unsafe { pattern.CurrentIsReadOnly() })
        .ok()
        .map(|read_only| read_only.as_bool())
}

fn focus_editability(element: &IUIAutomationElement, target: TargetSnapshot) -> (bool, bool) {
    let control_type = unsafe { element.CurrentControlType() }.ok();
    let value_is_read_only = value_is_read_only(element);
    let windows_terminal_input = control_type == Some(UIA_TextControlTypeId)
        && value_is_read_only != Some(true)
        && is_windows_terminal_input(element, target);
    let known_non_editable =
        reports_non_editable(control_type, value_is_read_only, windows_terminal_input);
    if known_non_editable {
        crate::diagnostic_line(&format!(
            "uia_focus editable=false control_type={:?} value_read_only={value_is_read_only:?}",
            control_type.map(|kind| kind.0)
        ));
    }
    (known_non_editable, windows_terminal_input)
}

fn is_windows_terminal_input(element: &IUIAutomationElement, target: TargetSnapshot) -> bool {
    let Ok(class_name) = (unsafe { element.CurrentClassName() }) else {
        return false;
    };
    let class_name = String::from_utf16_lossy(&class_name);
    matches_windows_terminal_input(
        target.process_id,
        &class_name,
        || {
            unsafe { element.CurrentProcessId() }
                .ok()
                .map(|pid| pid as u32)
        },
        || crate::target::process_path(target.process_id),
        || {
            unsafe { element.GetCurrentPattern(UIA_TextPatternId) }
                .and_then(|pattern| pattern.cast::<IUIAutomationTextPattern>())
                .is_ok()
        },
    )
}

fn matches_windows_terminal_input(
    target_pid: u32,
    class_name: &str,
    focused_pid: impl FnOnce() -> Option<u32>,
    image_path: impl FnOnce() -> Option<std::path::PathBuf>,
    has_text_pattern: impl FnOnce() -> bool,
) -> bool {
    // Windows Terminal exposes its keyboard input surface as a Text control.
    // Match that surface only, leaving other terminal controls under the normal guard.
    class_name == "TermControl"
        && focused_pid() == Some(target_pid)
        && image_path().as_deref().is_some_and(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("WindowsTerminal.exe"))
        })
        && has_text_pattern()
}

fn reports_non_editable(
    control_type: Option<UIA_CONTROLTYPE_ID>,
    value_is_read_only: Option<bool>,
    windows_terminal_input: bool,
) -> bool {
    // A provider with an incomplete or custom role can still be an editor.
    // Only use specific non-editor roles if it supplied no writable value.
    value_is_read_only.unwrap_or_else(|| {
        control_type.is_some_and(|control_type| {
            if windows_terminal_input && control_type == UIA_TextControlTypeId {
                return false;
            }
            [
                UIA_ButtonControlTypeId,
                UIA_CheckBoxControlTypeId,
                UIA_HyperlinkControlTypeId,
                UIA_ImageControlTypeId,
                UIA_MenuItemControlTypeId,
                UIA_RadioButtonControlTypeId,
                UIA_TextControlTypeId,
            ]
            .contains(&control_type)
        })
    })
}

fn full_text_from_element(
    element: &IUIAutomationElement,
) -> Result<Option<String>, SelectionError> {
    if let Ok(pattern) = unsafe { element.GetCurrentPattern(UIA_ValuePatternId) }
        .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>())
    {
        let value: BSTR = unsafe { pattern.CurrentValue() }
            .map_err(|error| automation_error("ValuePattern.CurrentValue", error))?;
        return Ok(Some(String::from_utf16_lossy(&value)));
    }

    let Some(pattern) = text_pattern(element) else {
        return Ok(None);
    };
    let range = unsafe { pattern.DocumentRange() }
        .map_err(|error| automation_error("TextPattern.DocumentRange", error))?;
    let value: BSTR = unsafe { range.GetText(MAX_SELECTION_CHARACTERS) }
        .map_err(|error| automation_error("DocumentRange.GetText", error))?;
    Ok(Some(String::from_utf16_lossy(&value)))
}

fn automation_error(operation: &'static str, error: windows::core::Error) -> SelectionError {
    SelectionError::Automation {
        operation,
        code: error.code().0,
    }
}

struct ComApartment;

impl ComApartment {
    fn initialize() -> Result<Self, SelectionError> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| SelectionError::Initialize(error.to_string()))?;
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[cfg(test)]
mod focus_tests {
    use super::{
        FOCUS_PROBE_FRESHNESS, FocusedTextObservation, FocusedTextOutcome, PendingFocusProbe,
        SelectionError, TextRequestKind, focus_fingerprint, reconcile_focused_observation,
    };
    use std::{sync::mpsc, time::Instant};

    #[test]
    fn only_positive_evidence_marks_a_focused_control_non_editable() {
        use windows::Win32::UI::Accessibility::{
            UIA_ButtonControlTypeId, UIA_ComboBoxControlTypeId, UIA_CustomControlTypeId,
            UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_TextControlTypeId,
        };

        assert!(super::reports_non_editable(
            Some(UIA_ButtonControlTypeId),
            None,
            false,
        ));
        assert!(super::reports_non_editable(
            Some(UIA_TextControlTypeId),
            None,
            false,
        ));
        assert!(super::reports_non_editable(
            Some(UIA_EditControlTypeId),
            Some(true),
            false,
        ));
        assert!(!super::reports_non_editable(
            Some(UIA_TextControlTypeId),
            Some(false),
            false,
        ));
        for plausible_editor in [
            None,
            Some(UIA_EditControlTypeId),
            Some(UIA_DocumentControlTypeId),
            Some(UIA_CustomControlTypeId),
            Some(UIA_ComboBoxControlTypeId),
        ] {
            assert!(!super::reports_non_editable(plausible_editor, None, false));
        }
    }

    #[test]
    fn a_window_or_page_is_not_mistaken_for_the_focused_text_field() {
        use super::FocusKind::{Control, ReadOnlyDocument, Window};
        use windows::Win32::UI::Accessibility::{
            UIA_CustomControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_PaneControlTypeId, UIA_WindowControlTypeId,
        };

        for (control_type, read_only, has_text, expected) in [
            // Chrome before its accessibility tree exists, then the text field.
            (Some(UIA_PaneControlTypeId), None, false, Window),
            (Some(UIA_EditControlTypeId), Some(false), true, Control),
            // Firefox names its window first and then the page.
            (Some(UIA_WindowControlTypeId), Some(true), false, Window),
            (
                Some(UIA_DocumentControlTypeId),
                Some(true),
                true,
                ReadOnlyDocument,
            ),
            // Editors with a generic role or a document role stay controls.
            (Some(UIA_PaneControlTypeId), None, true, Control),
            (Some(UIA_PaneControlTypeId), Some(false), false, Control),
            (Some(UIA_DocumentControlTypeId), None, true, Control),
            (Some(UIA_DocumentControlTypeId), Some(false), true, Control),
            (Some(UIA_CustomControlTypeId), None, false, Control),
            (None, None, false, Control),
        ] {
            assert_eq!(
                super::focus_kind(control_type, || read_only, || has_text),
                expected,
                "{control_type:?} {read_only:?} {has_text}"
            );
        }
    }

    #[test]
    fn insertion_waits_only_for_an_observation_that_would_refuse_the_text() {
        use super::FocusKind::{Control, ReadOnlyDocument, Window};

        assert!(!Control.is_worth_waiting(true));
        assert!(Window.is_worth_waiting(true));
        assert!(!Window.is_worth_waiting(false));
        assert!(ReadOnlyDocument.is_worth_waiting(false));
    }

    #[test]
    fn windows_terminal_text_focus_overrides_only_the_static_text_fallback() {
        use windows::Win32::UI::Accessibility::{UIA_ButtonControlTypeId, UIA_TextControlTypeId};

        assert!(!super::reports_non_editable(
            Some(UIA_TextControlTypeId),
            None,
            true
        ));
        assert!(super::reports_non_editable(
            Some(UIA_TextControlTypeId),
            Some(true),
            true
        ));
        assert!(super::reports_non_editable(
            Some(UIA_ButtonControlTypeId),
            None,
            true
        ));
    }

    #[test]
    fn windows_terminal_input_requires_the_focused_surface_and_owning_process() {
        for (pid, class, executable, has_pattern, expected) in [
            (Some(7), "TermControl", "WindowsTerminal.exe", true, true),
            (Some(7), "TermControl", "windowsterminal.EXE", true, true),
            (Some(8), "TermControl", "WindowsTerminal.exe", true, false),
            (None, "TermControl", "WindowsTerminal.exe", true, false),
            (Some(7), "TextBlock", "WindowsTerminal.exe", true, false),
            (Some(7), "TermControl", "WindowsTerminal.exe", false, false),
            (Some(7), "TermControl", "WindowsTerminal.com", true, false),
            (Some(7), "TermControl", "Terminal.exe", true, false),
        ] {
            assert_eq!(
                super::matches_windows_terminal_input(
                    7,
                    class,
                    || pid,
                    || Some(std::path::PathBuf::from(executable)),
                    || has_pattern,
                ),
                expected,
                "{pid:?} {class} {executable} {has_pattern}",
            );
        }
    }

    #[test]
    fn windows_terminal_input_requires_a_stable_runtime_id() {
        for runtime_id in [Some(vec![7]), None] {
            let stable = runtime_id.is_some();
            let current = FocusedTextOutcome::Observed(FocusedTextObservation {
                windows_terminal_input: true,
                ..Default::default()
            });
            assert_eq!(
                reconcile_focused_observation(Ok(current), false, false, runtime_id.clone()),
                Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
                    known_non_editable: !stable,
                    windows_terminal_input: stable,
                    runtime_id,
                    ..Default::default()
                })),
            );
        }
    }

    #[test]
    fn focus_probe_without_a_reply_does_not_wait() {
        let (response, receiver) = mpsc::channel();
        let probe = PendingFocusProbe { response: receiver };
        assert_eq!(probe.try_finish(), None);
        response
            .send(Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
                runtime_id: Some(vec![1, 2]),
                text: None,
                ..FocusedTextObservation::default()
            })))
            .unwrap();
        assert_eq!(
            probe.try_finish(),
            Some(FocusedTextOutcome::Observed(FocusedTextObservation {
                runtime_id: Some(vec![1, 2]),
                text: None,
                ..FocusedTextObservation::default()
            }))
        );
    }

    #[test]
    fn freshness_deadline_applies_to_probes_only() {
        let started = Instant::now();
        let deadline = started + FOCUS_PROBE_FRESHNESS;
        let probe = TextRequestKind::FocusProbe {
            deadline,
            check_editability: false,
        };
        assert!(!probe.expired(started));
        assert!(probe.expired(deadline));
        assert!(!TextRequestKind::FullText.expired(deadline));
    }

    #[test]
    fn focus_fingerprint_keeps_runtime_id_order() {
        let runtime_id = [42, -7, 9];
        let fingerprint = focus_fingerprint(&runtime_id);
        assert_eq!(fingerprint, focus_fingerprint(&runtime_id));
        assert_ne!(fingerprint, focus_fingerprint(&[42, 9, -7]));
        assert_ne!(fingerprint, focus_fingerprint(&[42, -7]));
    }

    #[test]
    fn a_password_focused_during_a_slow_read_blocks_delivery_even_after_provider_error() {
        for observed in [
            Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
                runtime_id: Some(vec![1]),
                text: Some("old editor".to_owned()),
                ..FocusedTextObservation::default()
            })),
            Err(SelectionError::Timeout),
        ] {
            assert_eq!(
                reconcile_focused_observation(observed, true, true, Some(vec![1])),
                Ok(FocusedTextOutcome::Protected)
            );
        }
    }

    #[test]
    fn a_different_focused_element_does_not_inherit_permission_from_the_old_editor() {
        assert_eq!(
            reconcile_focused_observation(
                Ok(FocusedTextOutcome::Unavailable),
                false,
                true,
                Some(vec![1])
            ),
            Ok(FocusedTextOutcome::TargetChanged),
        );
    }

    #[test]
    fn optional_text_failure_preserves_only_a_verified_identity() {
        assert_eq!(
            reconcile_focused_observation(
                Err(SelectionError::Timeout),
                false,
                false,
                Some(vec![7])
            ),
            Ok(FocusedTextOutcome::Observed(FocusedTextObservation {
                runtime_id: Some(vec![7]),
                text: None,
                ..FocusedTextObservation::default()
            }))
        );
        assert_eq!(
            reconcile_focused_observation(Err(SelectionError::Timeout), false, false, None),
            Err(SelectionError::Timeout)
        );
    }
}
