use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rust_protocol::{
    HotkeyAction, HotkeyBindings, HotkeyRejection, HotkeySpec, InputHostEvent, RequestId,
    SelectionCaptureTiming, SessionId, TargetSnapshot, TextActionIntent, UiaFocusSnapshot,
};
use windows_sys::Win32::{
    Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
            RegisterHotKey, UnregisterHotKey, VK_CONTROL, VK_ESCAPE, VK_F, VK_G, VK_K, VK_LCONTROL,
            VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
            VK_SHIFT, VK_SPACE, VK_V,
        },
        WindowsAndMessaging::{
            CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
            WM_SYSKEYUP,
        },
    },
};

use crate::{inject, selection_capture, target, uia_selection};

const INPUT_CONTROL: u32 = 1 << 0;
const INPUT_ALT: u32 = 1 << 1;
const INPUT_SHIFT: u32 = 1 << 2;
const INPUT_WINDOWS: u32 = 1 << 3;
const INPUT_SPACE: u32 = 1 << 4;
const INPUT_K: u32 = 1 << 5;
const INPUT_V: u32 = 1 << 6;
const INPUT_F: u32 = 1 << 7;
const INPUT_G: u32 = 1 << 8;
const INPUT_SELECTION_TRIGGER: u32 = 1 << 9;
const KEY_DOWN_BIT: u64 = 1;
const INJECTION_UNSAFE: u32 = INPUT_CONTROL
    | INPUT_ALT
    | INPUT_SHIFT
    | INPUT_WINDOWS
    | INPUT_SPACE
    | INPUT_K
    | INPUT_V
    | INPUT_F
    | INPUT_G;
const INPUT_RELEASE_STABILITY: Duration = Duration::from_millis(30);
const ASYNC_RECONCILIATION_DELAY: Duration = Duration::from_millis(75);
const COMMAND_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
/// A press up to this long starts a recording that goes on without the keys.
/// Nobody can say a word that fast, so a real hold is never mistaken for one.
const TAP_LIMIT_US: u64 = 300_000;
/// Windows waits up to a second before a held key repeats.
const KEY_REPEAT_GAP_US: u64 = 1_200_000;

static ACTIONS: OnceLock<Sender<QueuedHookAction>> = OnceLock::new();
static PHYSICAL_INPUT: AtomicU32 = AtomicU32::new(0);
// Each value pairs the last observed key state with the time of its edge.
static KEY_EDGES: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];
static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();
static LAST_PHYSICAL_CHANGE_US: AtomicU64 = AtomicU64::new(0);
static LAST_HOOK_EVENT_US: AtomicU64 = AtomicU64::new(0);
static SELECTION_BUSY: AtomicBool = AtomicBool::new(false);
static INPUT_PAUSED: AtomicBool = AtomicBool::new(false);
static TAP_TO_RECORD: AtomicBool = AtomicBool::new(false);
/// The dictation the dispatcher announced last, with the gesture it belongs to.
static OPEN_DICTATION: Mutex<Option<(SessionId, u64)>> = Mutex::new(None);
/// The last gesture whose recording ended without its shortcut. Zero is never
/// a gesture id.
static CLOSED_GESTURE: AtomicU64 = AtomicU64::new(0);
static SCREEN_CAPTURE_MODE: Mutex<ScreenCaptureMode> = Mutex::new(ScreenCaptureMode {
    request_id: None,
    escape_down: false,
});

pub const HOTKEY_ID_CORRECT_LAYOUT: i32 = 0x5141;
pub const HOTKEY_ID_INSERT_LAST: i32 = 0x5142;
pub const HOTKEY_ID_TRANSLATE: i32 = 0x5143;
pub const HOTKEY_ID_PAUSE_RESUME: i32 = 0x5144;
pub const HOTKEY_ID_SCREEN_TRANSLATE: i32 = 0x5145;
pub const HOTKEY_ID_REWRITE: i32 = 0x5146;
const HOTKEY_ID_ALTERNATE_OFFSET: i32 = 0x0100;

#[cfg(debug_assertions)]
static TRACE_EVENTS: OnceLock<std::sync::mpsc::SyncSender<HookTrace>> = OnceLock::new();
#[cfg(debug_assertions)]
static TRACE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static HOOK_STATE: RefCell<HotkeyState> = RefCell::new(HotkeyState::default());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventOrigin {
    Physical,
    OwnInjected,
    ForeignInjected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndReason {
    TriggerReleased,
    RequiredModifierReleased,
    PressedAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookAction {
    DictationStarted {
        gesture_id: u64,
    },
    DictationEnded {
        gesture_id: u64,
        reason: EndReason,
    },
    InsertLastRequested,
    SelectionRequested {
        intent: TextActionIntent,
        shortcut: HotkeySpec,
    },
    ScreenCaptureRequested,
    ScreenCaptureCancelled {
        request_id: RequestId,
    },
    PauseToggled,
}

struct QueuedHookAction {
    action: HookAction,
    target: Option<TargetSnapshot>,
}

impl QueuedHookAction {
    fn capture(action: HookAction, capture_target: impl FnOnce() -> TargetSnapshot) -> Self {
        let target = matches!(
            action,
            HookAction::DictationStarted { .. }
                | HookAction::InsertLastRequested
                | HookAction::SelectionRequested { .. }
        )
        .then(capture_target);
        Self { action, target }
    }

    fn text_target(&self) -> Result<TargetSnapshot, inject::InjectionError> {
        target::capture_text_target_from(self.target.unwrap_or_default())
    }
}

#[derive(Debug)]
struct ScreenCaptureMode {
    request_id: Option<RequestId>,
    escape_down: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum GestureState {
    #[default]
    Idle,
    Active {
        gesture_id: u64,
    },
    /// The shortcut was tapped: recording goes on until the next press.
    HandsFree {
        gesture_id: u64,
        /// The keys of the tap itself are up, so they belong to the user again.
        keys_released: bool,
    },
    Draining {
        gesture_id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureStateName {
    Idle,
    Active,
    HandsFree,
    Draining,
}

#[derive(Clone)]
struct PhysicalKeys {
    down: [bool; 256],
}

impl Default for PhysicalKeys {
    fn default() -> Self {
        Self { down: [false; 256] }
    }
}

#[derive(Default)]
struct HotkeyState {
    keys: PhysicalKeys,
    gesture: GestureState,
    next_gesture_id: u64,
    consumed_command_keys: PhysicalKeys,
    bindings: HotkeyBindings,
    tap_to_record: bool,
    pressed_at_us: u64,
    closed_gesture: u64,
    /// When the dictation key was last swallowed after a recovery. The user may
    /// still hold it, and its repeats must not be typed into the window.
    trailing_trigger_us: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct HookDecision {
    suppress: bool,
    action: Option<HookAction>,
    state_before: GestureStateName,
    state_after: GestureStateName,
    repeated: bool,
}

#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy)]
struct HookTrace {
    sequence_number: u64,
    timestamp_unix_ms: u64,
    vk: u16,
    key_down: bool,
    key_up: bool,
    origin: EventOrigin,
    state_before: GestureStateName,
    state_after: GestureStateName,
    repeated: bool,
    suppressed: bool,
    gesture_id: Option<u64>,
    action: Option<HookAction>,
}

pub fn initialize(events: Sender<InputHostEvent>) -> io::Result<()> {
    let _ = MONOTONIC_ORIGIN.set(Instant::now());
    let (action_sender, action_receiver) = mpsc::channel();
    ACTIONS
        .set(action_sender)
        .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "hotkeys already initialized"))?;
    thread::Builder::new()
        .name("input-action-dispatcher".to_owned())
        .spawn(move || dispatch_actions(action_receiver, events))?;

    #[cfg(debug_assertions)]
    {
        let (trace_sender, trace_receiver) = mpsc::sync_channel(4096);
        let _ = TRACE_EVENTS.set(trace_sender);
        thread::Builder::new()
            .name("input-event-trace".to_owned())
            .spawn(move || {
                while let Ok(trace) = trace_receiver.recv() {
                    write_trace(trace);
                }
            })?;
    }

    Ok(())
}

pub unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) };
    }

    let input = unsafe { &*(data as *const KBDLLHOOKSTRUCT) };
    let message_kind = message as u32;
    let key_down = message_kind == WM_KEYDOWN || message_kind == WM_SYSKEYDOWN;
    let key_up = message_kind == WM_KEYUP || message_kind == WM_SYSKEYUP;
    if !key_down && !key_up {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) };
    }

    let origin = classify_event(input.flags, input.dwExtraInfo);
    if origin == EventOrigin::OwnInjected {
        trace_injected_event(input, key_down, key_up, origin);
        return unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) };
    }

    let now = monotonic_us();
    if let Some(edge) = KEY_EDGES.get(input.vkCode as usize) {
        edge.store((now << 1) | u64::from(key_down), Ordering::Release);
    }

    if origin == EventOrigin::Physical
        && let Some(decision) = screen_capture_key_event(input.vkCode as u16, key_down, key_up)
    {
        if let Some(action) = decision.action {
            let _ = dispatch_hook_action(action);
        }
        trace_actionable_event(input, key_down, key_up, origin, decision);
        return if decision.suppress {
            1
        } else {
            unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) }
        };
    }

    let previous_hook_event = LAST_HOOK_EVENT_US.swap(now, Ordering::AcqRel);
    let needs_reconciliation =
        previous_hook_event == 0 || now.saturating_sub(previous_hook_event) >= 1_000_000;
    let (recovery_action, mut decision, physical_mask) = HOOK_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.refresh();
        let recovery_action = needs_reconciliation
            .then(|| {
                PhysicalKeys::from_async_except(
                    input.vkCode as u16,
                    &state.keys,
                    HotkeyAction::ALL
                        .into_iter()
                        .map(|action| state.bindings.binding(action).spec.virtual_key),
                )
            })
            .and_then(|keys| state.reconcile(keys));
        let decision = state.process_event(input.vkCode as u16, key_down, key_up, now);
        (recovery_action, decision, state.keys.input_mask())
    });
    LAST_PHYSICAL_CHANGE_US.store(now, Ordering::Release);
    PHYSICAL_INPUT.store(physical_mask, Ordering::Release);

    if let Some(action) = recovery_action {
        let _ = dispatch_hook_action(action);
    }

    if let Some(action) = decision.action
        && !dispatch_hook_action(action)
        && let HookAction::DictationStarted { gesture_id } = action
    {
        HOOK_STATE.with(|state| state.borrow_mut().rollback_start(gesture_id));
        decision.suppress = false;
        decision.state_after = GestureStateName::Idle;
    }

    trace_actionable_event(input, key_down, key_up, origin, decision);
    if decision.suppress {
        1
    } else {
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, message, data) }
    }
}

fn classify_event(flags: u32, extra_info: usize) -> EventOrigin {
    if extra_info == inject::SYNTHETIC_MARKER {
        EventOrigin::OwnInjected
    } else if flags & LLKHF_INJECTED != 0 {
        EventOrigin::ForeignInjected
    } else {
        EventOrigin::Physical
    }
}

/// Whether a short press of the dictation shortcut records until the next press.
pub fn set_tap_to_record(enabled: bool) {
    TAP_TO_RECORD.store(enabled, Ordering::Release);
}

/// The pause the user set before this process was restarted.
pub fn set_paused(paused: bool) {
    INPUT_PAUSED.store(paused, Ordering::Release);
}

/// The desktop no longer records this session. Without this a hands-free
/// recording that was refused, broke off or reached its time limit would
/// swallow the next press of the shortcut as its own end.
pub fn release_dictation(session_id: SessionId) {
    let open = *OPEN_DICTATION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((open_session, gesture_id)) = open
        && open_session == session_id
    {
        CLOSED_GESTURE.store(gesture_id, Ordering::Release);
    }
}

pub fn set_screen_capture_mode(request_id: RequestId, active: bool) {
    let mut mode = SCREEN_CAPTURE_MODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if active {
        mode.request_id = Some(request_id);
        mode.escape_down = false;
    } else if mode.request_id == Some(request_id) {
        mode.request_id = None;
    }
}

fn screen_capture_key_event(
    virtual_key: u16,
    key_down: bool,
    key_up: bool,
) -> Option<HookDecision> {
    if virtual_key != VK_ESCAPE {
        return None;
    }
    let mut mode = SCREEN_CAPTURE_MODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let action = if key_down && !mode.escape_down {
        let request_id = mode.request_id.take()?;
        mode.escape_down = true;
        Some(HookAction::ScreenCaptureCancelled { request_id })
    } else if mode.escape_down {
        if key_up {
            mode.escape_down = false;
        }
        None
    } else {
        return None;
    };
    Some(HookDecision {
        suppress: true,
        action,
        state_before: GestureStateName::Idle,
        state_after: GestureStateName::Idle,
        repeated: key_down && action.is_none(),
    })
}

fn dispatch_hook_action(action: HookAction) -> bool {
    if action == HookAction::PauseToggled {
        INPUT_PAUSED.fetch_xor(true, Ordering::AcqRel);
    }
    if matches!(action, HookAction::SelectionRequested { .. })
        && SELECTION_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return true;
    }

    let sent = ACTIONS.get().is_some_and(|actions| {
        // Pin focus to the hotkey edge. Protection checks still run on the dispatcher.
        actions
            .send(QueuedHookAction::capture(action, target::capture_target))
            .is_ok()
    });
    if !sent && matches!(action, HookAction::SelectionRequested { .. }) {
        SELECTION_BUSY.store(false, Ordering::Release);
    }
    sent
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyApplyError {
    pub action: HotkeyAction,
    pub reason: HotkeyRejection,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyApplyOutcome {
    pub bindings: HotkeyBindings,
    pub failures: Vec<HotkeyApplyError>,
}

impl std::fmt::Display for HotkeyApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for HotkeyApplyError {}

trait RegistrationBackend {
    fn register(&mut self, id: i32, spec: HotkeySpec) -> Result<(), u32>;
    fn unregister(&mut self, id: i32);
}

struct Win32RegistrationBackend;

impl RegistrationBackend for Win32RegistrationBackend {
    fn register(&mut self, id: i32, spec: HotkeySpec) -> Result<(), u32> {
        let modifiers = win32_hotkey_modifiers(spec) | MOD_NOREPEAT;
        if unsafe {
            RegisterHotKey(
                std::ptr::null_mut(),
                id,
                modifiers,
                u32::from(spec.virtual_key),
            )
        } != 0
        {
            Ok(())
        } else {
            Err(unsafe { GetLastError() })
        }
    }

    fn unregister(&mut self, id: i32) {
        unsafe {
            let _ = UnregisterHotKey(std::ptr::null_mut(), id);
        }
    }
}

pub struct RegisteredHotkeys {
    backend: Box<dyn RegistrationBackend>,
    registrations: Vec<(HotkeyAction, i32, HotkeySpec)>,
    bindings: HotkeyBindings,
}

fn dormant_startup_bindings() -> HotkeyBindings {
    let mut bindings = HotkeyBindings::default();
    for action in HotkeyAction::ALL {
        bindings.binding_mut(action).enabled = false;
    }
    bindings
}

impl RegisteredHotkeys {
    pub fn dormant_for_current_thread() -> Result<Self, HotkeyApplyError> {
        Self::dormant_with_backend(Box::new(Win32RegistrationBackend))
    }

    fn dormant_with_backend(
        backend: Box<dyn RegistrationBackend>,
    ) -> Result<Self, HotkeyApplyError> {
        // This is a private protocol state, not a user configuration.  In
        // particular, it intentionally leaves the mandatory recovery chord
        // unregistered until the desktop submits the persisted bindings.
        // User-supplied configurations still pass through `apply` and the
        // normal strict validator.
        let bindings = dormant_startup_bindings();
        let registered = Self {
            backend,
            registrations: Vec::new(),
            bindings: bindings.clone(),
        };
        set_hook_bindings(bindings)?;
        Ok(registered)
    }

    #[cfg(test)]
    fn with_backend(
        backend: Box<dyn RegistrationBackend>,
        bindings: HotkeyBindings,
    ) -> Result<Self, HotkeyApplyError> {
        rust_app_core::hotkeys::validate(&bindings).map_err(validation_error)?;
        let mut registered = Self {
            backend,
            registrations: Vec::new(),
            bindings: bindings.clone(),
        };
        registered.install(&bindings)?;
        set_hook_bindings(bindings.clone())?;
        registered.bindings = bindings;
        Ok(registered)
    }

    pub fn apply(
        &mut self,
        bindings: HotkeyBindings,
    ) -> Result<HotkeyApplyOutcome, HotkeyApplyError> {
        rust_app_core::hotkeys::validate(&bindings).map_err(validation_error)?;
        if hook_gesture_active() {
            return Err(HotkeyApplyError {
                action: HotkeyAction::Dictate,
                reason: HotkeyRejection::Busy,
                message: "Finish the active dictation before changing shortcuts.".to_owned(),
            });
        }

        // Reconcile one action at a time. A conflict in one global shortcut
        // must not roll back another shortcut Windows has already accepted.
        // Each individual replacement remains atomic: register it under the
        // inactive id first, then release the old id.
        let mut effective = self.bindings.clone();
        let mut failures = Vec::new();
        for action in registered_actions() {
            let replacement = *bindings.binding(action);
            let existing = self
                .registrations
                .iter()
                .position(|(registered_action, _, _)| *registered_action == action);

            if !replacement.enabled {
                if let Some(index) = existing {
                    self.remove_registration(index);
                }
                *effective.binding_mut(action) = replacement;
                continue;
            }

            if existing.is_some_and(|index| self.registrations[index].2 == replacement.spec) {
                *effective.binding_mut(action) = replacement;
                continue;
            }

            let uses_primary = existing
                .map(|index| self.registrations[index].1 == hotkey_id(action, false))
                .unwrap_or(false);
            let id = hotkey_id(action, uses_primary);
            if let Err(code) = self.register_command(action, id, replacement.spec) {
                if existing.is_none() {
                    let actual = effective.binding_mut(action);
                    actual.spec = replacement.spec;
                    actual.enabled = false;
                }
                failures.push(registration_error(action, code));
                continue;
            }
            if let Some(index) = existing {
                self.remove_registration(index);
            }
            self.registrations.push((action, id, replacement.spec));
            *effective.binding_mut(action) = replacement;
        }

        *effective.binding_mut(HotkeyAction::Dictate) = bindings.dictate;
        set_hook_bindings(effective.clone())?;
        self.bindings = effective.clone();
        Ok(HotkeyApplyOutcome {
            bindings: effective,
            failures,
        })
    }

    #[must_use]
    #[cfg(test)]
    pub fn bindings(&self) -> &HotkeyBindings {
        &self.bindings
    }

    #[must_use]
    pub fn action_for_message(
        &self,
        id: i32,
        combination: LPARAM,
    ) -> Option<(HotkeyAction, HotkeySpec)> {
        let combination = combination as u32 & !MOD_NOREPEAT;
        self.registrations
            .iter()
            .find_map(|(action, registered_id, spec)| {
                (*registered_id == id
                    && !uses_side_aware_hook(*spec)
                    && registered_hotkey_combination(*spec) == combination)
                    .then_some((*action, *spec))
            })
    }

    #[cfg(test)]
    fn install(&mut self, bindings: &HotkeyBindings) -> Result<(), HotkeyApplyError> {
        for action in registered_actions() {
            let binding = bindings.binding(action);
            if !binding.enabled {
                continue;
            }
            let id = hotkey_id(action, false);
            self.register_command(action, id, binding.spec)
                .map_err(|code| registration_error(action, code))?;
            self.registrations.push((action, id, binding.spec));
        }
        Ok(())
    }

    fn register_command(
        &mut self,
        action: HotkeyAction,
        id: i32,
        spec: HotkeySpec,
    ) -> Result<(), u32> {
        if self
            .registrations
            .iter()
            .any(|(registered, _, assigned)| *registered != action && *assigned == spec)
        {
            return Err(ERROR_HOTKEY_ALREADY_REGISTERED);
        }
        self.backend.register(id, spec)?;
        if uses_side_aware_hook(spec) {
            // Probe availability, then release the OS registration. An OS-held
            // Ctrl+Alt shortcut also consumes AltGr combinations as text keys.
            self.backend.unregister(id);
        }
        Ok(())
    }

    fn remove_registration(&mut self, index: usize) {
        let (_, id, spec) = self.registrations.remove(index);
        if !uses_side_aware_hook(spec) {
            self.backend.unregister(id);
        }
    }
}

impl Drop for RegisteredHotkeys {
    fn drop(&mut self) {
        while !self.registrations.is_empty() {
            self.remove_registration(self.registrations.len() - 1);
        }
    }
}

const fn hotkey_id(action: HotkeyAction, alternate: bool) -> i32 {
    let base = match action {
        HotkeyAction::CorrectLayout => HOTKEY_ID_CORRECT_LAYOUT,
        HotkeyAction::InsertLast => HOTKEY_ID_INSERT_LAST,
        HotkeyAction::Translate => HOTKEY_ID_TRANSLATE,
        HotkeyAction::ScreenTranslate => HOTKEY_ID_SCREEN_TRANSLATE,
        HotkeyAction::Rewrite => HOTKEY_ID_REWRITE,
        HotkeyAction::PauseResume => HOTKEY_ID_PAUSE_RESUME,
        HotkeyAction::Dictate => unreachable!(),
    };
    if alternate {
        base + HOTKEY_ID_ALTERNATE_OFFSET
    } else {
        base
    }
}

fn registered_hotkey_combination(spec: HotkeySpec) -> u32 {
    // WM_HOTKEY packs the modifiers in the low word and the virtual key in the high word.
    (u32::from(spec.virtual_key) << 16) | win32_hotkey_modifiers(spec)
}

const fn win32_hotkey_modifiers(spec: HotkeySpec) -> u32 {
    let mut modifiers = 0;
    if spec.modifiers.control {
        modifiers |= MOD_CONTROL;
    }
    if spec.modifiers.alt {
        modifiers |= MOD_ALT;
    }
    if spec.modifiers.shift {
        modifiers |= MOD_SHIFT;
    }
    if spec.modifiers.windows {
        modifiers |= MOD_WIN;
    }
    modifiers
}

const fn uses_side_aware_hook(spec: HotkeySpec) -> bool {
    spec.modifiers.control && spec.modifiers.alt
}

const fn registered_actions() -> [HotkeyAction; 6] {
    [
        HotkeyAction::CorrectLayout,
        HotkeyAction::InsertLast,
        HotkeyAction::Translate,
        HotkeyAction::ScreenTranslate,
        HotkeyAction::Rewrite,
        HotkeyAction::PauseResume,
    ]
}

fn validation_error(error: rust_app_core::hotkeys::HotkeyValidationError) -> HotkeyApplyError {
    HotkeyApplyError {
        action: error.action,
        reason: error.reason,
        message: error.message,
    }
}

fn registration_error(action: HotkeyAction, code: u32) -> HotkeyApplyError {
    HotkeyApplyError {
        action,
        reason: HotkeyRejection::RegistrationFailed,
        message: format!(
            "Windows refused {action:?}; the shortcut may be used by another application (error {code})."
        ),
    }
}

pub fn dispatch_registered_action(action: HotkeyAction, shortcut: HotkeySpec) -> bool {
    let hook_action = hook_action_for(action, shortcut);
    if hook_action != HookAction::PauseToggled && INPUT_PAUSED.load(Ordering::Acquire) {
        return true;
    }
    if matches!(hook_action, HookAction::SelectionRequested { .. })
        && let Some(trigger_edge) = KEY_EDGES.get(usize::from(shortcut.virtual_key))
    {
        // WM_HOTKEY may arrive after release or without a matching hook event.
        let physical = sample_selection_input(shortcut, trigger_edge, &mut false);
        reconcile_physical_mask(selection_modifier_mask(shortcut), physical);
    }
    dispatch_hook_action(hook_action)
}

pub(crate) fn has_unobserved_held_hotkey() -> bool {
    // The timer runs on the hook owner thread, outside the hook callback.
    let last_event = LAST_HOOK_EVENT_US.load(Ordering::Acquire);
    if monotonic_us().saturating_sub(last_event) < 200_000 {
        return false;
    }
    HOOK_STATE.with(|state| {
        let state = state.borrow();
        let mut specs = HotkeyAction::ALL.into_iter().filter_map(|action| {
            let binding = state.bindings.binding(action);
            (binding.enabled
                && (action == HotkeyAction::Dictate || uses_side_aware_hook(binding.spec)))
            .then_some((action, binding.spec))
        });
        let physical = PhysicalKeys::from_async_except(
            u16::MAX,
            &state.keys,
            specs.clone().map(|(_, spec)| spec.virtual_key),
        );
        specs.any(|(action, spec)| {
            let held = |keys: &PhysicalKeys| {
                if action == HotkeyAction::Dictate {
                    keys.dictation_chord_held(spec)
                } else {
                    keys.command_chord_held(spec)
                }
            };
            held(&physical) && !held(&state.keys)
        })
    })
}

/// Whether the dictation keys are up although the hook still counts them as
/// held. Windows removes a hook that answers too late, and keys released on
/// the lock screen never reach it: the recording then ran to its time limit
/// and the shortcut stayed dead.
pub(crate) fn has_lost_release() -> bool {
    HOOK_STATE.with(|state| {
        let state = state.borrow();
        let spec = state.bindings.dictate.spec;
        state.gesture.holds_keys()
            && lost_release(
                spec,
                &PhysicalKeys::from_async_except(u16::MAX, &state.keys, [spec.virtual_key]),
            )
    })
}

/// Ends the dictation whose release was lost.
pub(crate) fn recover_lost_release() {
    let action = HOOK_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.refresh();
        state.recover(monotonic_us())
    });
    PHYSICAL_INPUT.store(0, Ordering::Release);
    if let Some(action) = action {
        let _ = dispatch_hook_action(action);
    }
}

/// Only the modifiers are evidence. The hook swallows the trigger key, so
/// Windows can report it as up while the user holds it.
fn lost_release(spec: HotkeySpec, physical: &PhysicalKeys) -> bool {
    let modifiers = spec.modifiers;
    (modifiers.control || modifiers.alt || modifiers.shift || modifiers.windows)
        && (!modifiers.control || !physical.control())
        && (!modifiers.alt || !physical.alt())
        && (!modifiers.shift || !physical.shift())
        && (!modifiers.windows || !physical.windows())
}

fn hook_gesture_active() -> bool {
    HOOK_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.refresh();
        !matches!(state.gesture, GestureState::Idle)
    })
}

fn set_hook_bindings(bindings: HotkeyBindings) -> Result<(), HotkeyApplyError> {
    if hook_gesture_active() {
        return Err(HotkeyApplyError {
            action: HotkeyAction::Dictate,
            reason: HotkeyRejection::Busy,
            message: "Finish the active dictation before changing shortcuts.".to_owned(),
        });
    }
    HOOK_STATE.with(|state| state.borrow_mut().bindings = bindings);
    Ok(())
}

const fn hook_action_for(action: HotkeyAction, shortcut: HotkeySpec) -> HookAction {
    match action {
        HotkeyAction::CorrectLayout => HookAction::SelectionRequested {
            intent: TextActionIntent::CorrectLayout,
            shortcut,
        },
        HotkeyAction::InsertLast => HookAction::InsertLastRequested,
        HotkeyAction::Translate => HookAction::SelectionRequested {
            intent: TextActionIntent::Translate,
            shortcut,
        },
        HotkeyAction::ScreenTranslate => HookAction::ScreenCaptureRequested,
        HotkeyAction::Rewrite => HookAction::SelectionRequested {
            intent: TextActionIntent::Rewrite,
            shortcut,
        },
        HotkeyAction::PauseResume => HookAction::PauseToggled,
        HotkeyAction::Dictate => unreachable!(),
    }
}

#[cfg(test)]
fn registered_hotkey_action(id: i32) -> Option<HookAction> {
    registered_actions().into_iter().find_map(|action| {
        (id == hotkey_id(action, false) || id == hotkey_id(action, true))
            .then(|| hook_action_for(action, HotkeyBindings::default().binding(action).spec))
    })
}

fn text_target_failure(
    error: inject::InjectionError,
    protected_message: &'static str,
) -> (&'static str, &'static str) {
    match error {
        inject::InjectionError::TargetChanged => (
            "target_changed",
            "Focus changed before the shortcut could run.",
        ),
        _ => ("protected_field", protected_message),
    }
}

/// What the insertion must find again, as far as the key-press probe could tell.
fn recorded_focus(probed: Option<uia_selection::FocusedTextOutcome>) -> Option<UiaFocusSnapshot> {
    match probed? {
        uia_selection::FocusedTextOutcome::Observed(observation) => observation
            .runtime_id
            .as_deref()
            .map(uia_selection::focus_fingerprint)
            .map(UiaFocusSnapshot::Element),
        uia_selection::FocusedTextOutcome::TargetChanged => Some(UiaFocusSnapshot::Changed),
        uia_selection::FocusedTextOutcome::Protected => Some(UiaFocusSnapshot::Protected),
        uia_selection::FocusedTextOutcome::Unavailable => None,
    }
}

struct ActiveDictation {
    session_id: SessionId,
    target: TargetSnapshot,
    focus_probe: Option<uia_selection::PendingFocusProbe>,
}

fn dispatch_actions(actions: mpsc::Receiver<QueuedHookAction>, events: Sender<InputHostEvent>) {
    let mut sessions: HashMap<u64, ActiveDictation> = HashMap::new();
    while let Ok(queued) = actions.recv() {
        match queued.action {
            HookAction::DictationStarted { gesture_id } => {
                // Gestures never overlap. Anything left here belongs to a
                // hands-free recording that ended without a second press.
                sessions.clear();
                let session_id = SessionId::new();
                let target = match queued.text_target() {
                    Ok(target) => target,
                    Err(error) => {
                        CLOSED_GESTURE.store(gesture_id, Ordering::Release);
                        let (code, message) = text_target_failure(
                            error,
                            "Dictation is disabled in password or protected fields.",
                        );
                        let _ = events.send(InputHostEvent::Failed {
                            session_id: None,
                            request_id: None,
                            code: code.to_owned(),
                            message: message.to_owned(),
                        });
                        continue;
                    }
                };
                sessions.insert(
                    gesture_id,
                    ActiveDictation {
                        session_id,
                        target,
                        focus_probe: uia_selection::begin_focus_probe(target),
                    },
                );
                *OPEN_DICTATION
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((session_id, gesture_id));
                crate::last_insertion::forget();
                if events
                    .send(InputHostEvent::DictationBegin {
                        session_id,
                        started_unix_ms: unix_ms(),
                        target,
                    })
                    .is_err()
                {
                    sessions.remove(&gesture_id);
                    break;
                }
            }
            HookAction::DictationEnded {
                gesture_id,
                reason: _,
            } => {
                if let Some(ActiveDictation {
                    session_id,
                    mut target,
                    focus_probe,
                }) = sessions.remove(&gesture_id)
                {
                    // Only the element recorded at key press travels with the
                    // dictation. Whether the window is still in front matters when
                    // the text is inserted, and the insertion checks it there: one
                    // sample at key release refused text whenever a notification or
                    // a menu was in front for that instant.
                    target.uia_focus = recorded_focus(
                        focus_probe
                            .as_ref()
                            .and_then(uia_selection::PendingFocusProbe::try_finish),
                    );
                    if events
                        .send(InputHostEvent::DictationEnd { session_id, target })
                        .is_err()
                    {
                        break;
                    }
                }
            }
            HookAction::InsertLastRequested => {
                let target = match queued.text_target() {
                    Ok(target) => target,
                    Err(error) => {
                        let (code, message) = text_target_failure(
                            error,
                            "Text insertion is disabled in password or protected fields.",
                        );
                        let _ = events.send(InputHostEvent::Failed {
                            session_id: None,
                            request_id: None,
                            code: format!("insert_last_{code}"),
                            message: message.to_owned(),
                        });
                        continue;
                    }
                };
                crate::diagnostic_line(&format!(
                    "hotkey action=insert_last target_pid={} target_hwnd={}",
                    target.process_id, target.window_handle
                ));
                if events
                    .send(InputHostEvent::InsertLastRequested { target })
                    .is_err()
                {
                    break;
                }
            }
            HookAction::SelectionRequested { intent, shortcut } => {
                let target = match queued.text_target() {
                    Ok(target) => target,
                    Err(error) => {
                        SELECTION_BUSY.store(false, Ordering::Release);
                        let (_, message) = text_target_failure(
                            error,
                            "Selected-text actions are disabled in protected fields.",
                        );
                        let _ = events.send(InputHostEvent::SelectionCaptureFailed {
                            request_id: RequestId::new(),
                            nothing_selected: false,
                            message: message.to_owned(),
                        });
                        continue;
                    }
                };
                crate::diagnostic_line(&format!(
                    "hotkey action=selection intent={intent:?} target_pid={} target_hwnd={}",
                    target.process_id, target.window_handle
                ));
                if let Err(error) =
                    begin_selection_capture(intent, shortcut, target, events.clone())
                {
                    SELECTION_BUSY.store(false, Ordering::Release);
                    crate::diagnostic_line(&format!(
                        "selection_capture result=thread_start_failed error={error}"
                    ));
                }
            }
            HookAction::ScreenCaptureRequested => {
                let request_id = RequestId::new();
                if events
                    .send(InputHostEvent::ScreenCaptureRequested { request_id })
                    .is_err()
                {
                    break;
                }
            }
            HookAction::ScreenCaptureCancelled { request_id } => {
                if events
                    .send(InputHostEvent::ScreenCaptureCancelled { request_id })
                    .is_err()
                {
                    break;
                }
            }
            HookAction::PauseToggled => {
                let _ = events.send(InputHostEvent::PauseChanged {
                    paused: INPUT_PAUSED.load(Ordering::Acquire),
                });
            }
        }
    }
}

fn begin_selection_capture(
    intent: TextActionIntent,
    shortcut: HotkeySpec,
    target: TargetSnapshot,
    events: Sender<InputHostEvent>,
) -> io::Result<()> {
    let request_id = RequestId::new();
    let started_unix_ms = unix_ms();
    events
        .send(InputHostEvent::SelectionCaptureStarted {
            request_id,
            intent,
            target,
            started_unix_ms,
        })
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "desktop event stream closed"))?;
    let failure_events = events.clone();
    thread::Builder::new()
        .name("selection-capture".to_owned())
        .spawn(move || {
            let _busy_guard = SelectionBusyGuard;
            let capture_started = Instant::now();
            // UI Automation is read-only, so a successful result can start the
            // translation before the command chord is released. Clipboard copy
            // and every later insertion remain behind the explicit release gate.
            let pending_uia = selection_capture::begin_uia_capture(target);
            let release_started = Instant::now();
            let uia_capture = selection_capture::await_uia_capture(target, pending_uia);

            let uia_ms = match uia_capture {
                Ok(selection_capture::UiaCapture::Captured(captured)) => {
                    dispatch_early_uia_selection(
                        &events,
                        request_id,
                        intent,
                        shortcut,
                        target,
                        captured,
                        &capture_started,
                        &release_started,
                    );
                    return;
                }
                Ok(selection_capture::UiaCapture::ClipboardFallback { uia_ms }) => uia_ms,
                Err(error) => {
                    crate::diagnostic_line(&format!(
                        "selection_capture request={} pid={} result=failed error={error} \
elapsed_ms={}",
                        request_id,
                        target.process_id,
                        capture_started.elapsed().as_millis(),
                    ));
                    let _ = events.send(InputHostEvent::SelectionCaptureFailed {
                        request_id,
                        nothing_selected: false,
                        message: match error {
                            selection_capture::CaptureError::Protected => {
                                "Selected text is protected.".to_owned()
                            }
                            selection_capture::CaptureError::Clipboard(error) => error.to_string(),
                        },
                    });
                    return;
                }
            };

            if !wait_for_selection_release(shortcut, COMMAND_RELEASE_TIMEOUT) {
                crate::diagnostic_line(&format!(
                    "selection_capture request={} pid={} stage=hotkey_release result=timeout \
physical_mask={:#x}",
                    request_id,
                    target.process_id,
                    PHYSICAL_INPUT.load(Ordering::Acquire),
                ));
                let _ = events.send(InputHostEvent::SelectionCaptureFailed {
                    request_id,
                    nothing_selected: false,
                    message: "Release the translation shortcut before trying again.".to_owned(),
                });
                return;
            }
            let release_wait_ms = release_started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            let captured = if intent == TextActionIntent::Rewrite {
                selection_capture::capture_for_rewrite(
                    target,
                    uia_ms,
                    crate::last_insertion::in_window(target).as_deref(),
                )
            } else {
                selection_capture::capture_clipboard_after_release(target, uia_ms)
            };
            match captured {
                Ok(captured) if !captured.text.trim().is_empty() => {
                    let total_ms = capture_started
                        .elapsed()
                        .as_millis()
                        .try_into()
                        .unwrap_or(u64::MAX);
                    crate::diagnostic_line(&format!(
                        "selection_capture request={} pid={} method={:?} \
result=success chars={} release_wait_ms=Some({}) uia_ms={:?} clipboard_ms={:?} total_ms={}",
                        request_id,
                        target.process_id,
                        captured.method,
                        captured.text.chars().count(),
                        release_wait_ms,
                        captured.uia_ms,
                        captured.clipboard_ms,
                        total_ms,
                    ));
                    let mut target = target;
                    target.selection_rect = captured.selection_rect;
                    let _ = events.send(InputHostEvent::SelectionCaptured {
                        request_id,
                        intent,
                        target,
                        text: captured.text,
                        timing: SelectionCaptureTiming {
                            release_wait_ms: Some(release_wait_ms),
                            uia_ms: captured.uia_ms,
                            clipboard_ms: captured.clipboard_ms,
                            total_ms,
                        },
                    });
                }
                Ok(_) => {
                    let _ = events.send(InputHostEvent::SelectionCaptureFailed {
                        request_id,
                        nothing_selected: true,
                        message: "The selection is empty.".to_owned(),
                    });
                }
                Err(error) => {
                    crate::diagnostic_line(&format!(
                        "selection_capture request={} pid={} result=failed error={error} elapsed_ms={}",
                        request_id,
                        target.process_id,
                        capture_started.elapsed().as_millis(),
                    ));
                    let _ = events.send(InputHostEvent::SelectionCaptureFailed {
                        request_id,
                        nothing_selected: error.is_empty_selection(),
                        message: error.to_string(),
                    });
                }
            }
        })
        .map(|_| ())
        .inspect_err(|error| {
            let _ = failure_events.send(InputHostEvent::SelectionCaptureFailed {
                request_id,
                nothing_selected: false,
                message: format!("could not start selection capture: {error}"),
            });
        })
}

#[allow(clippy::too_many_arguments)]
fn dispatch_early_uia_selection(
    events: &Sender<InputHostEvent>,
    request_id: RequestId,
    intent: TextActionIntent,
    shortcut: HotkeySpec,
    target: TargetSnapshot,
    captured: selection_capture::CapturedSelection,
    capture_started: &Instant,
    release_started: &Instant,
) {
    if captured.text.trim().is_empty() {
        crate::diagnostic_line(&format!(
            "selection_capture request={} pid={} result=empty elapsed_ms={}",
            request_id,
            target.process_id,
            capture_started.elapsed().as_millis(),
        ));
        let _ = events.send(InputHostEvent::SelectionCaptureFailed {
            request_id,
            nothing_selected: true,
            message: "The selection is empty.".to_owned(),
        });
        return;
    }

    let released_at_capture = wait_for_selection_release(shortcut, Duration::ZERO);
    let capture_ready_ms = capture_started
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    let release_wait_ms = released_at_capture.then(|| {
        release_started
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    });
    crate::diagnostic_line(&format!(
        "selection_capture request={} pid={} method={:?} result=success chars={} \
release_wait_ms={:?} uia_ms={:?} clipboard_ms=None total_ms={}",
        request_id,
        target.process_id,
        captured.method,
        captured.text.chars().count(),
        release_wait_ms,
        captured.uia_ms,
        capture_ready_ms,
    ));
    let mut target = target;
    target.selection_rect = captured.selection_rect;
    if events
        .send(InputHostEvent::SelectionCaptured {
            request_id,
            intent,
            target,
            text: captured.text,
            timing: SelectionCaptureTiming {
                release_wait_ms,
                uia_ms: captured.uia_ms,
                clipboard_ms: None,
                total_ms: capture_ready_ms,
            },
        })
        .is_err()
    {
        return;
    }

    if released_at_capture {
        return;
    }

    if wait_for_selection_release(shortcut, COMMAND_RELEASE_TIMEOUT) {
        let release_wait_ms = release_started
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        crate::diagnostic_line(&format!(
            "selection_capture request={} pid={} stage=input_release \
result=success release_wait_ms={}",
            request_id, target.process_id, release_wait_ms,
        ));
        let _ = events.send(InputHostEvent::SelectionInputReleased {
            request_id,
            release_wait_ms,
        });
    } else {
        let message =
            "The translation shortcut was not released before the safety timeout.".to_owned();
        crate::diagnostic_line(&format!(
            "selection_capture request={} pid={} stage=input_release \
result=timeout physical_mask={:#x}",
            request_id,
            target.process_id,
            PHYSICAL_INPUT.load(Ordering::Acquire),
        ));
        let _ = events.send(InputHostEvent::SelectionInputReleaseFailed {
            request_id,
            message,
        });
    }
}

struct SelectionBusyGuard;

impl Drop for SelectionBusyGuard {
    fn drop(&mut self) {
        SELECTION_BUSY.store(false, Ordering::Release);
    }
}

#[must_use]
pub fn injection_is_safe() -> bool {
    PHYSICAL_INPUT.load(Ordering::Acquire) & INJECTION_UNSAFE == 0
}

#[must_use]
pub fn wait_until_injection_safe(timeout: Duration) -> bool {
    wait_for_mask_clear(INJECTION_UNSAFE, timeout, INPUT_RELEASE_STABILITY)
}

fn wait_for_mask_clear(mask: u32, timeout: Duration, stable_for: Duration) -> bool {
    wait_for_mask_clear_using(
        mask,
        timeout,
        stable_for,
        || PHYSICAL_INPUT.load(Ordering::Acquire),
        || LAST_PHYSICAL_CHANGE_US.load(Ordering::Acquire),
        || PhysicalKeys::from_async_except(u16::MAX, &PhysicalKeys::default(), []).input_mask(),
        |sampled| reconcile_physical_mask(mask, sampled),
    )
}

fn wait_for_mask_clear_using(
    mask: u32,
    timeout: Duration,
    stable_for: Duration,
    mut load_input: impl FnMut() -> u32,
    mut load_last_change_us: impl FnMut() -> u64,
    mut sample_async_input: impl FnMut() -> u32,
    mut reconcile: impl FnMut(u32),
) -> bool {
    let started = Instant::now();
    loop {
        if load_input() & mask == 0 {
            let last_change = load_last_change_us();
            let stable_us = stable_for.as_micros().try_into().unwrap_or(u64::MAX);
            if monotonic_us().saturating_sub(last_change) >= stable_us {
                return true;
            }
        }
        // LL hooks can miss a key-up while focus crosses integrity/session
        // boundaries. A one-shot sample is insufficient: users commonly keep
        // the modifiers held beyond the initial 75 ms. Reconcile only the bits
        // this caller is waiting for, repeatedly and outside the hook callback,
        // then require the normal stability window before accepting release.
        if started.elapsed() >= ASYNC_RECONCILIATION_DELAY {
            reconcile(sample_async_input());
        }
        if started.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn reconcile_physical_mask(mask: u32, sampled: u32) {
    let previous = PHYSICAL_INPUT
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some((current & !mask) | (sampled & mask))
        })
        .unwrap_or_else(|current| current);
    let reconciled = (previous & !mask) | (sampled & mask);
    if reconciled != previous {
        LAST_PHYSICAL_CHANGE_US.store(monotonic_us(), Ordering::Release);
        LAST_HOOK_EVENT_US.store(0, Ordering::Release);
    }
}

fn wait_for_selection_release(shortcut: HotkeySpec, timeout: Duration) -> bool {
    let modifiers = selection_modifier_mask(shortcut);
    let Some(trigger_edge) = KEY_EDGES.get(usize::from(shortcut.virtual_key)) else {
        return false;
    };
    let mut saw_async_press = false;
    wait_for_mask_clear_using(
        modifiers | INPUT_SELECTION_TRIGGER,
        timeout,
        INPUT_RELEASE_STABILITY,
        || {
            selection_input_mask(
                PHYSICAL_INPUT.load(Ordering::Acquire),
                trigger_edge.load(Ordering::Acquire) & KEY_DOWN_BIT != 0,
            )
        },
        || {
            LAST_PHYSICAL_CHANGE_US
                .load(Ordering::Acquire)
                .max(trigger_edge.load(Ordering::Acquire) >> 1)
        },
        || sample_selection_input(shortcut, trigger_edge, &mut saw_async_press),
        |sampled| reconcile_physical_mask(modifiers, sampled),
    )
}

fn sample_selection_input(
    shortcut: HotkeySpec,
    trigger_edge: &AtomicU64,
    saw_async_press: &mut bool,
) -> u32 {
    let observed = trigger_edge.load(Ordering::Acquire);
    let keys =
        PhysicalKeys::from_async_except(u16::MAX, &PhysicalKeys::default(), [shortcut.virtual_key]);
    let trigger_down = keys.is_down(shortcut.virtual_key);
    if selection_trigger_may_reconcile(
        uses_side_aware_hook(shortcut),
        trigger_down,
        saw_async_press,
    ) && (observed == 0 || trigger_down != (observed & KEY_DOWN_BIT != 0))
    {
        // With no matching hook event, stability starts at this observation.
        let sampled = (monotonic_us() << 1) | u64::from(trigger_down);
        // Keep a key event that arrived during the asynchronous sample.
        let _ =
            trigger_edge.compare_exchange(observed, sampled, Ordering::AcqRel, Ordering::Acquire);
    }
    keys.input_mask()
}

fn selection_trigger_may_reconcile(
    suppressed_by_hook: bool,
    asynchronously_down: bool,
    saw_async_press: &mut bool,
) -> bool {
    *saw_async_press |= asynchronously_down;
    // A suppressed key need not appear down in GetAsyncKeyState. Do not
    // treat a negative sample alone as evidence that the user released it.
    !suppressed_by_hook || *saw_async_press
}

const fn selection_input_mask(physical_mask: u32, trigger_down: bool) -> u32 {
    if trigger_down {
        physical_mask | INPUT_SELECTION_TRIGGER
    } else {
        physical_mask
    }
}

const fn selection_modifier_mask(shortcut: HotkeySpec) -> u32 {
    let mut mask = 0;
    if shortcut.modifiers.control {
        mask |= INPUT_CONTROL;
    }
    if shortcut.modifiers.alt {
        mask |= INPUT_ALT;
    }
    if shortcut.modifiers.shift {
        mask |= INPUT_SHIFT;
    }
    if shortcut.modifiers.windows {
        mask |= INPUT_WINDOWS;
    }
    mask
}

fn monotonic_us() -> u64 {
    MONOTONIC_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .try_into()
        .unwrap_or(u64::MAX)
}

impl HotkeyState {
    /// Every key counts as released, although the trigger may still be down.
    fn recover(&mut self, now_us: u64) -> Option<HookAction> {
        let trigger_down = self.keys.is_down(self.bindings.dictate.spec.virtual_key);
        self.trailing_trigger_us = trigger_down.then_some(now_us);
        self.reconcile(PhysicalKeys::default())
    }

    /// Whether this is the end of a press that `recover` cut off. A key that
    /// is held repeats without a longer pause; later it is a new press.
    fn trails_recovery(
        &mut self,
        virtual_key: u16,
        key_down: bool,
        key_up: bool,
        now_us: u64,
    ) -> bool {
        let spec = self.bindings.dictate.spec;
        let Some(last) = self.trailing_trigger_us else {
            return false;
        };
        if virtual_key != spec.virtual_key {
            return false;
        }
        let held = key_down
            && now_us.saturating_sub(last) <= KEY_REPEAT_GAP_US
            && !self.keys.required_modifiers_down(spec);
        self.trailing_trigger_us = held.then_some(now_us);
        held || key_up
    }

    fn reconcile(&mut self, keys: PhysicalKeys) -> Option<HookAction> {
        self.keys = keys;
        for (consumed, down) in self
            .consumed_command_keys
            .down
            .iter_mut()
            .zip(self.keys.down)
        {
            *consumed &= down;
        }
        match self.gesture {
            GestureState::Active { gesture_id }
                if !self.keys.dictation_chord_held(self.bindings.dictate.spec) =>
            {
                let reason = if !self.keys.is_down(self.bindings.dictate.spec.virtual_key) {
                    EndReason::TriggerReleased
                } else {
                    EndReason::RequiredModifierReleased
                };
                self.gesture = if self
                    .keys
                    .dictation_chord_released(self.bindings.dictate.spec)
                {
                    GestureState::Idle
                } else {
                    GestureState::Draining { gesture_id }
                };
                Some(HookAction::DictationEnded { gesture_id, reason })
            }
            GestureState::HandsFree { gesture_id, .. }
                if self
                    .keys
                    .dictation_chord_released(self.bindings.dictate.spec) =>
            {
                self.gesture = GestureState::HandsFree {
                    gesture_id,
                    keys_released: true,
                };
                None
            }
            GestureState::Draining { .. }
                if self
                    .keys
                    .dictation_chord_released(self.bindings.dictate.spec) =>
            {
                self.gesture = GestureState::Idle;
                None
            }
            _ => None,
        }
    }

    /// Takes over what other threads decided since the last key event.
    fn refresh(&mut self) {
        self.tap_to_record = TAP_TO_RECORD.load(Ordering::Acquire);
        self.close(CLOSED_GESTURE.load(Ordering::Acquire));
    }

    fn close(&mut self, closed_gesture: u64) {
        self.closed_gesture = closed_gesture;
        if let GestureState::HandsFree {
            gesture_id,
            keys_released,
        } = self.gesture
            && gesture_id == closed_gesture
        {
            self.gesture = if keys_released {
                GestureState::Idle
            } else {
                GestureState::Draining { gesture_id }
            };
        }
    }

    fn process_event(
        &mut self,
        virtual_key: u16,
        key_down: bool,
        key_up: bool,
        now_us: u64,
    ) -> HookDecision {
        self.process_event_at_pause_state(
            virtual_key,
            key_down,
            key_up,
            INPUT_PAUSED.load(Ordering::Acquire),
            now_us,
        )
    }

    fn process_event_at_pause_state(
        &mut self,
        virtual_key: u16,
        key_down: bool,
        key_up: bool,
        paused: bool,
        now_us: u64,
    ) -> HookDecision {
        let state_before = self.gesture.name();
        if self.trails_recovery(virtual_key, key_down, key_up, now_us) {
            return HookDecision {
                suppress: true,
                action: None,
                state_before,
                state_after: state_before,
                repeated: key_down,
            };
        }
        let was_down = self.keys.is_down(virtual_key);
        self.keys.set(virtual_key, key_down, key_up);
        let repeated = key_down && was_down;
        let mut suppress = false;
        let mut action = None;
        let dictate = self.bindings.dictate;

        match self.gesture {
            GestureState::Idle => {
                if dictate.enabled
                    && !paused
                    && virtual_key == dictate.spec.virtual_key
                    && key_down
                    && !repeated
                    && self.keys.dictation_chord_held(dictate.spec)
                {
                    let gesture_id = self.next_gesture_id.max(1);
                    self.next_gesture_id = gesture_id.saturating_add(1);
                    self.gesture = GestureState::Active { gesture_id };
                    self.pressed_at_us = now_us;
                    suppress = true;
                    action = Some(HookAction::DictationStarted { gesture_id });
                }
            }
            GestureState::Active { gesture_id } => {
                if virtual_key == dictate.spec.virtual_key {
                    suppress = true;
                }
                let trigger_released = virtual_key == dictate.spec.virtual_key && key_up;
                let required_modifier_released = key_up
                    && modifier_belongs_to(dictate.spec, virtual_key)
                    && !self.keys.required_modifiers_down(dictate.spec);
                let keys_released = self.keys.dictation_chord_released(dictate.spec);
                if (trigger_released || required_modifier_released)
                    && self.tap_to_record
                    && gesture_id != self.closed_gesture
                    && now_us.saturating_sub(self.pressed_at_us) <= TAP_LIMIT_US
                {
                    self.gesture = GestureState::HandsFree {
                        gesture_id,
                        keys_released,
                    };
                } else if trigger_released || required_modifier_released {
                    let reason = if trigger_released {
                        EndReason::TriggerReleased
                    } else {
                        EndReason::RequiredModifierReleased
                    };
                    self.gesture = if keys_released {
                        GestureState::Idle
                    } else {
                        GestureState::Draining { gesture_id }
                    };
                    action = Some(HookAction::DictationEnded { gesture_id, reason });
                }
            }
            GestureState::HandsFree {
                gesture_id,
                keys_released,
            } => {
                let is_trigger = virtual_key == dictate.spec.virtual_key;
                if is_trigger
                    && key_down
                    && !repeated
                    && self.keys.dictation_chord_held(dictate.spec)
                {
                    // Also while input is paused: the pause must not leave the
                    // microphone open with no way to stop it.
                    self.gesture = GestureState::Draining { gesture_id };
                    suppress = true;
                    action = Some(HookAction::DictationEnded {
                        gesture_id,
                        reason: EndReason::PressedAgain,
                    });
                } else if !keys_released {
                    suppress = is_trigger;
                    self.gesture = GestureState::HandsFree {
                        gesture_id,
                        keys_released: self.keys.dictation_chord_released(dictate.spec),
                    };
                }
            }
            GestureState::Draining { gesture_id: _ } => {
                if virtual_key == dictate.spec.virtual_key {
                    suppress = true;
                }
                if self.keys.dictation_chord_released(dictate.spec) {
                    self.gesture = GestureState::Idle;
                }
            }
        }

        // During a hands-free recording the keyboard belongs to the user, the
        // other shortcuts included.
        let keyboard_is_free = matches!(
            self.gesture,
            GestureState::Idle
                | GestureState::HandsFree {
                    keys_released: true,
                    ..
                }
        );
        if !keyboard_is_free || suppress || action.is_some() {
            return HookDecision {
                suppress,
                action,
                state_before,
                state_after: self.gesture.name(),
                repeated,
            };
        }

        if self.consumed_command_keys.is_down(virtual_key) {
            self.consumed_command_keys.set(virtual_key, false, key_up);
            suppress = true;
        } else if key_down && !repeated {
            action = registered_actions().into_iter().find_map(|command| {
                let binding = self.bindings.binding(command);
                (binding.enabled
                    && uses_side_aware_hook(binding.spec)
                    && binding.spec.virtual_key == virtual_key
                    && (!paused || command == HotkeyAction::PauseResume)
                    && self.keys.command_chord_held(binding.spec))
                .then(|| hook_action_for(command, binding.spec))
            });
            if action.is_some() {
                self.consumed_command_keys.set(virtual_key, true, false);
                suppress = true;
            }
        }

        HookDecision {
            suppress,
            action,
            state_before,
            state_after: self.gesture.name(),
            repeated,
        }
    }

    fn rollback_start(&mut self, gesture_id: u64) {
        if self.gesture == (GestureState::Active { gesture_id }) {
            self.gesture = GestureState::Idle;
        }
    }
}

impl GestureState {
    /// Whether the hook still waits for the release of the dictation keys.
    const fn holds_keys(self) -> bool {
        match self {
            Self::Idle
            | Self::HandsFree {
                keys_released: true,
                ..
            } => false,
            Self::Active { .. } | Self::Draining { .. } | Self::HandsFree { .. } => true,
        }
    }

    const fn name(self) -> GestureStateName {
        match self {
            Self::Idle => GestureStateName::Idle,
            Self::Active { .. } => GestureStateName::Active,
            Self::HandsFree { .. } => GestureStateName::HandsFree,
            Self::Draining { .. } => GestureStateName::Draining,
        }
    }
}

impl PhysicalKeys {
    fn from_async_except(
        excluded_key: u16,
        previous: &Self,
        configured_keys: impl IntoIterator<Item = u16>,
    ) -> Self {
        let mut keys = Self::default();
        for virtual_key in [
            VK_CONTROL,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_MENU,
            VK_LMENU,
            VK_RMENU,
            VK_SHIFT,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LWIN,
            VK_RWIN,
            VK_SPACE,
            VK_K,
            VK_V,
            VK_F,
            VK_G,
        ]
        .into_iter()
        .chain(configured_keys)
        {
            if usize::from(virtual_key) >= keys.down.len() {
                continue;
            }
            let down = if virtual_key == excluded_key {
                previous.is_down(virtual_key)
            } else {
                (unsafe { GetAsyncKeyState(i32::from(virtual_key)) }) < 0
            };
            keys.down[usize::from(virtual_key)] = down;
        }
        keys
    }

    fn is_down(&self, virtual_key: u16) -> bool {
        self.down
            .get(usize::from(virtual_key))
            .copied()
            .unwrap_or(false)
    }

    fn set(&mut self, virtual_key: u16, key_down: bool, key_up: bool) {
        if let Some(state) = self.down.get_mut(usize::from(virtual_key)) {
            if key_down {
                *state = true;
            } else if key_up {
                *state = false;
            }
        }
    }

    fn any(&self, keys: &[u16]) -> bool {
        keys.iter().any(|key| self.is_down(*key))
    }

    fn control(&self) -> bool {
        self.any(&[VK_CONTROL, VK_LCONTROL, VK_RCONTROL])
    }

    fn alt(&self) -> bool {
        self.any(&[VK_MENU, VK_LMENU, VK_RMENU])
    }

    fn command_control(&self) -> bool {
        self.any(&[VK_CONTROL, VK_LCONTROL]) && !self.is_down(VK_RCONTROL)
    }

    fn command_alt(&self) -> bool {
        self.any(&[VK_MENU, VK_LMENU]) && !self.is_down(VK_RMENU)
    }

    fn shift(&self) -> bool {
        self.any(&[VK_SHIFT, VK_LSHIFT, VK_RSHIFT])
    }

    fn windows(&self) -> bool {
        self.any(&[VK_LWIN, VK_RWIN])
    }

    fn required_modifiers_down(&self, spec: HotkeySpec) -> bool {
        (!spec.modifiers.control || self.command_control())
            && (!spec.modifiers.alt || self.command_alt())
            && (!spec.modifiers.shift || self.shift())
            && (!spec.modifiers.windows || self.windows())
    }

    fn dictation_chord_held(&self, spec: HotkeySpec) -> bool {
        self.required_modifiers_down(spec)
            && self.is_down(spec.virtual_key)
            && (spec.modifiers.control == self.command_control())
            && (spec.modifiers.alt == self.command_alt())
            && (spec.modifiers.shift == self.shift())
            && (spec.modifiers.windows == self.windows())
    }

    fn command_chord_held(&self, spec: HotkeySpec) -> bool {
        // The side-aware hook owns Ctrl+Alt commands. Either Control key
        // works; only left Alt is eligible so AltGr can still produce text.
        self.is_down(spec.virtual_key)
            && self.control()
            && self.command_alt()
            && (spec.modifiers.shift == self.shift())
            && (spec.modifiers.windows == self.windows())
    }

    fn dictation_chord_released(&self, spec: HotkeySpec) -> bool {
        !self.is_down(spec.virtual_key)
            && (!spec.modifiers.control || !self.control())
            && (!spec.modifiers.alt || !self.alt())
            && (!spec.modifiers.shift || !self.shift())
            && (!spec.modifiers.windows || !self.windows())
    }

    fn input_mask(&self) -> u32 {
        let mut mask = 0;
        if self.control() {
            mask |= INPUT_CONTROL;
        }
        if self.alt() {
            mask |= INPUT_ALT;
        }
        if self.shift() {
            mask |= INPUT_SHIFT;
        }
        if self.windows() {
            mask |= INPUT_WINDOWS;
        }
        if self.is_down(VK_SPACE) {
            mask |= INPUT_SPACE;
        }
        if self.is_down(VK_K) {
            mask |= INPUT_K;
        }
        if self.is_down(VK_V) {
            mask |= INPUT_V;
        }
        if self.is_down(VK_F) {
            mask |= INPUT_F;
        }
        if self.is_down(VK_G) {
            mask |= INPUT_G;
        }
        mask
    }
}

fn is_command_control(virtual_key: u16) -> bool {
    matches!(virtual_key, VK_CONTROL | VK_LCONTROL)
}

fn is_command_alt(virtual_key: u16) -> bool {
    matches!(virtual_key, VK_MENU | VK_LMENU)
}

fn modifier_belongs_to(spec: HotkeySpec, virtual_key: u16) -> bool {
    (spec.modifiers.control && is_command_control(virtual_key))
        || (spec.modifiers.alt && is_command_alt(virtual_key))
        || (spec.modifiers.shift && matches!(virtual_key, VK_SHIFT | VK_LSHIFT | VK_RSHIFT))
        || (spec.modifiers.windows && matches!(virtual_key, VK_LWIN | VK_RWIN))
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(debug_assertions)]
fn trace_actionable_event(
    input: &KBDLLHOOKSTRUCT,
    key_down: bool,
    key_up: bool,
    origin: EventOrigin,
    decision: HookDecision,
) {
    if !should_trace(input.vkCode as u16, decision) {
        return;
    }
    emit_trace(HookTrace {
        sequence_number: TRACE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        timestamp_unix_ms: unix_ms(),
        vk: input.vkCode as u16,
        key_down,
        key_up,
        origin,
        state_before: decision.state_before,
        state_after: decision.state_after,
        repeated: decision.repeated,
        suppressed: decision.suppress,
        gesture_id: decision.action.and_then(action_gesture_id),
        action: decision.action,
    });
}

#[cfg(not(debug_assertions))]
fn trace_actionable_event(
    _input: &KBDLLHOOKSTRUCT,
    _key_down: bool,
    _key_up: bool,
    _origin: EventOrigin,
    decision: HookDecision,
) {
    let _ = (decision.state_before, decision.repeated);
}

#[cfg(debug_assertions)]
fn trace_injected_event(
    input: &KBDLLHOOKSTRUCT,
    key_down: bool,
    key_up: bool,
    origin: EventOrigin,
) {
    if !is_hotkey_key(input.vkCode as u16) {
        return;
    }
    let state = HOOK_STATE.with(|state| state.borrow().gesture.name());
    emit_trace(HookTrace {
        sequence_number: TRACE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        timestamp_unix_ms: unix_ms(),
        vk: input.vkCode as u16,
        key_down,
        key_up,
        origin,
        state_before: state,
        state_after: state,
        repeated: false,
        suppressed: false,
        gesture_id: None,
        action: None,
    });
}

#[cfg(not(debug_assertions))]
fn trace_injected_event(
    _input: &KBDLLHOOKSTRUCT,
    _key_down: bool,
    _key_up: bool,
    _origin: EventOrigin,
) {
}

#[cfg(debug_assertions)]
fn emit_trace(trace: HookTrace) {
    if let Some(events) = TRACE_EVENTS.get() {
        let _ = events.try_send(trace);
    }
}

#[cfg(debug_assertions)]
fn should_trace(virtual_key: u16, decision: HookDecision) -> bool {
    is_hotkey_key(virtual_key)
        || decision.suppress
        || decision.action.is_some()
        || decision.state_before != decision.state_after
}

#[cfg(debug_assertions)]
const fn is_hotkey_key(virtual_key: u16) -> bool {
    matches!(
        virtual_key,
        VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LWIN
            | VK_RWIN
            | VK_SPACE
            | VK_K
            | VK_V
            | VK_F
            | VK_G
    )
}

#[cfg(debug_assertions)]
fn write_trace(trace: HookTrace) {
    eprintln!(
        "input_trace sequence={} timestamp_ms={} vk={} down={} up={} \
origin={:?} state_before={:?} state_after={:?} repeated={} suppressed={} \
gesture_id={:?} action={:?}",
        trace.sequence_number,
        trace.timestamp_unix_ms,
        trace.vk,
        trace.key_down,
        trace.key_up,
        trace.origin,
        trace.state_before,
        trace.state_after,
        trace.repeated,
        trace.suppressed,
        trace.gesture_id,
        trace.action,
    );
}

#[cfg(debug_assertions)]
const fn action_gesture_id(action: HookAction) -> Option<u64> {
    match action {
        HookAction::DictationStarted { gesture_id }
        | HookAction::DictationEnded { gesture_id, .. } => Some(gesture_id),
        HookAction::InsertLastRequested
        | HookAction::SelectionRequested { .. }
        | HookAction::ScreenCaptureRequested
        | HookAction::ScreenCaptureCancelled { .. }
        | HookAction::PauseToggled => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        rc::Rc,
        time::Duration,
    };

    use rust_protocol::{HotkeyAction, HotkeyBindings, HotkeySpec, RequestId, TextActionIntent};

    use super::{
        EndReason, EventOrigin, GestureState, HOTKEY_ID_CORRECT_LAYOUT, HOTKEY_ID_INSERT_LAST,
        HOTKEY_ID_TRANSLATE, HookAction, HotkeyState, INPUT_ALT, INPUT_CONTROL, INPUT_F, INPUT_K,
        PhysicalKeys, RegisteredHotkeys, RegistrationBackend, classify_event, monotonic_us,
        registered_hotkey_action, screen_capture_key_event, selection_modifier_mask,
        set_screen_capture_mode, wait_for_mask_clear_using,
    };

    use crate::inject::SYNTHETIC_MARKER;
    use windows_sys::Win32::UI::{
        Input::KeyboardAndMouse::{
            VK_ESCAPE, VK_F, VK_K, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL,
            VK_RMENU, VK_SPACE, VK_V,
        },
        WindowsAndMessaging::LLKHF_INJECTED,
    };

    #[derive(Clone, Default)]
    struct FakeRegistrationBackend {
        active: Rc<RefCell<HashMap<i32, HotkeySpec>>>,
        fail_spec: Rc<Cell<Option<HotkeySpec>>>,
    }

    #[test]
    fn a_dictation_without_a_named_field_stays_open_for_insertion() {
        use crate::uia_selection::{FocusedTextObservation, FocusedTextOutcome, focus_fingerprint};
        use rust_protocol::UiaFocusSnapshot;

        let observed = |runtime_id: Option<Vec<i32>>| {
            Some(FocusedTextOutcome::Observed(FocusedTextObservation {
                runtime_id,
                ..Default::default()
            }))
        };
        for (probed, expected) in [
            (None, None),
            (Some(FocusedTextOutcome::Unavailable), None),
            (observed(None), None),
            (
                observed(Some(vec![42, 7])),
                Some(UiaFocusSnapshot::Element(focus_fingerprint(&[42, 7]))),
            ),
            (
                Some(FocusedTextOutcome::TargetChanged),
                Some(UiaFocusSnapshot::Changed),
            ),
            (
                Some(FocusedTextOutcome::Protected),
                Some(UiaFocusSnapshot::Protected),
            ),
        ] {
            assert_eq!(super::recorded_focus(probed), expected);
        }
    }

    #[test]
    fn queued_text_actions_keep_their_target_when_focus_changes() {
        let original = rust_protocol::TargetSnapshot {
            window_handle: 100,
            process_id: 200,
            thread_id: 300,
            focused_window_handle: Some(3010),
            ..Default::default()
        };
        let other = rust_protocol::TargetSnapshot {
            window_handle: 101,
            process_id: 201,
            thread_id: 301,
            focused_window_handle: Some(3011),
            ..Default::default()
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let foreground = Cell::new(original);
        for action in [
            HookAction::SelectionRequested {
                intent: TextActionIntent::Translate,
                shortcut: HotkeySpec::control_alt(VK_F),
            },
            HookAction::DictationStarted { gesture_id: 1 },
            HookAction::InsertLastRequested,
        ] {
            let queued = super::QueuedHookAction::capture(action, || foreground.get());
            assert!(sender.send(queued).is_ok());
        }
        foreground.set(other);
        for _ in 0..3 {
            let queued = receiver.recv().unwrap();
            assert_eq!(queued.target, Some(original));
            assert_ne!(queued.target, Some(foreground.get()));
        }
        let queued = super::QueuedHookAction::capture(HookAction::PauseToggled, || {
            panic!("pausing does not require a foreground target")
        });
        assert!(queued.target.is_none());
    }

    #[test]
    fn dormant_startup_registers_nothing_then_accepts_the_persisted_configuration() {
        let backend = FakeRegistrationBackend::default();
        let observer = backend.clone();
        let mut registered = RegisteredHotkeys::dormant_with_backend(Box::new(backend)).unwrap();

        assert!(observer.active.borrow().is_empty());

        let outcome = registered.apply(HotkeyBindings::default()).unwrap();

        assert!(outcome.failures.is_empty());
        assert!(observer.active.borrow().is_empty());
        assert!(outcome.bindings.pause_resume.enabled);
        assert_eq!(
            registered.action_for_message(
                super::HOTKEY_ID_PAUSE_RESUME,
                super::registered_hotkey_combination(outcome.bindings.pause_resume.spec) as isize,
            ),
            None
        );
    }

    #[test]
    fn a_held_pause_chord_is_reported_and_pause_can_move_to_a_free_one() {
        let backend = FakeRegistrationBackend::default();
        let observer = backend.clone();
        let held = HotkeySpec::control_alt(u16::from(b'P'));
        observer.fail_spec.set(Some(held));
        let mut registered = RegisteredHotkeys::dormant_with_backend(Box::new(backend)).unwrap();

        // Start-up: the desktop submits the user's saved choice.
        let outcome = registered.apply(HotkeyBindings::default()).unwrap();
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].action, HotkeyAction::PauseResume);
        assert_eq!(
            outcome.failures[0].reason,
            rust_protocol::HotkeyRejection::RegistrationFailed
        );
        assert!(!outcome.bindings.pause_resume.enabled);
        assert!(!observer.active.borrow().values().any(|spec| *spec == held));
        assert!(observer.active.borrow().is_empty());
        assert!(outcome.bindings.insert_last.enabled);

        // The user records a free chord for pause in the editor.
        let mut free = HotkeySpec::control_alt(u16::from(b'O'));
        free.modifiers.alt = false;
        free.modifiers.shift = true;
        let mut moved = HotkeyBindings::default();
        moved.pause_resume.spec = free;
        let outcome = registered.apply(moved).unwrap();
        assert!(outcome.failures.is_empty());
        assert!(outcome.bindings.pause_resume.enabled);
        assert_eq!(outcome.bindings.pause_resume.spec, free);
        assert!(observer.active.borrow().values().any(|spec| *spec == free));
        assert_eq!(observer.active.borrow().len(), 1);
    }

    #[test]
    fn screen_capture_escape_is_consumed_once_and_mode_is_released() {
        let request_id = RequestId::new();
        set_screen_capture_mode(request_id, true);

        let down = screen_capture_key_event(VK_ESCAPE, true, false).unwrap();
        assert!(down.suppress);
        assert_eq!(
            down.action,
            Some(HookAction::ScreenCaptureCancelled { request_id })
        );

        let repeated = screen_capture_key_event(VK_ESCAPE, true, false).unwrap();
        assert!(repeated.suppress);
        assert!(repeated.action.is_none());

        let up = screen_capture_key_event(VK_ESCAPE, false, true).unwrap();
        assert!(up.suppress);
        assert!(up.action.is_none());
        assert!(screen_capture_key_event(VK_ESCAPE, true, false).is_none());
    }

    #[test]
    fn screen_translation_hotkey_has_a_typed_action() {
        assert_eq!(
            super::hook_action_for(
                HotkeyAction::ScreenTranslate,
                HotkeyBindings::default().screen_translate.spec,
            ),
            HookAction::ScreenCaptureRequested
        );
    }

    impl RegistrationBackend for FakeRegistrationBackend {
        fn register(&mut self, id: i32, spec: HotkeySpec) -> Result<(), u32> {
            if self.fail_spec.get() == Some(spec) {
                return Err(1409);
            }
            self.active.borrow_mut().insert(id, spec);
            Ok(())
        }

        fn unregister(&mut self, id: i32) {
            self.active.borrow_mut().remove(&id);
        }
    }

    #[test]
    fn one_refused_shortcut_does_not_roll_back_an_unrelated_accepted_change() {
        let backend = FakeRegistrationBackend::default();
        let observer = backend.clone();
        let mut registered =
            RegisteredHotkeys::with_backend(Box::new(backend), HotkeyBindings::default()).unwrap();
        let mut replacement = HotkeyBindings::default();
        replacement.correct_layout.spec = HotkeySpec::control_alt(u16::from(b'H'));
        replacement.translate.spec = HotkeySpec::control_alt(u16::from(b'J'));
        replacement.translate.enabled = true;
        observer.fail_spec.set(Some(replacement.translate.spec));

        let outcome = registered.apply(replacement).unwrap();

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].action, HotkeyAction::Translate);
        assert_eq!(
            registered.bindings().correct_layout.spec,
            HotkeySpec::control_alt(u16::from(b'H'))
        );
        assert!(!registered.bindings().translate.enabled);
        assert!(observer.active.borrow().is_empty());
    }

    #[test]
    fn partial_startup_conflict_cannot_take_a_later_enabled_translate_shortcut_down() {
        let backend = FakeRegistrationBackend::default();
        let observer = backend.clone();
        let mut registered =
            RegisteredHotkeys::with_backend(Box::new(backend), HotkeyBindings::default()).unwrap();
        let pause_index = registered
            .registrations
            .iter()
            .position(|(action, _, _)| *action == HotkeyAction::PauseResume)
            .unwrap();
        let (_, pause_id, _) = registered.registrations.remove(pause_index);
        registered.backend.unregister(pause_id);
        registered.bindings.pause_resume.enabled = false;

        let mut requested = HotkeyBindings::default();
        requested.translate.enabled = true;
        observer.fail_spec.set(Some(requested.pause_resume.spec));

        let outcome = registered.apply(requested).unwrap();

        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].action, HotkeyAction::PauseResume);
        assert!(outcome.bindings.translate.enabled);
        assert!(!outcome.bindings.pause_resume.enabled);
        assert!(observer.active.borrow().is_empty());
    }

    #[test]
    fn a_disabled_action_releases_its_registered_chord() {
        let backend = FakeRegistrationBackend::default();
        let observer = backend.clone();
        let mut bindings = HotkeyBindings::default();
        for action in [HotkeyAction::Translate, HotkeyAction::InsertLast] {
            let binding = bindings.binding_mut(action);
            binding.enabled = true;
            binding.spec.modifiers.alt = false;
            binding.spec.modifiers.shift = true;
        }
        let mut registered =
            RegisteredHotkeys::with_backend(Box::new(backend), bindings.clone()).unwrap();
        bindings.translate.enabled = false;
        registered.apply(bindings).unwrap();

        assert!(
            !observer
                .active
                .borrow()
                .contains_key(&super::HOTKEY_ID_TRANSLATE)
        );
        assert!(
            observer
                .active
                .borrow()
                .contains_key(&super::HOTKEY_ID_INSERT_LAST)
        );
    }

    #[test]
    fn a_custom_dictation_trigger_owns_the_hold_gesture() {
        let mut state = HotkeyState::default();
        state.bindings.dictate.spec = HotkeySpec::control_alt(u16::from(b'G'));
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);

        assert!(event(&mut state, VK_SPACE, true).action.is_none());
        let begin = event(&mut state, u16::from(b'G'), true);
        let end = event(&mut state, u16::from(b'G'), false);

        assert!(matches!(
            begin.action,
            Some(HookAction::DictationStarted { .. })
        ));
        assert_eq!(gesture_id(begin.action), gesture_id(end.action));
    }

    #[test]
    fn paused_input_leaves_the_dictation_chord_untouched() {
        let mut state = HotkeyState::default();
        state.process_event_at_pause_state(VK_LCONTROL, true, false, true, 0);
        state.process_event_at_pause_state(VK_LMENU, true, false, true, 0);

        let decision = state.process_event_at_pause_state(VK_SPACE, true, false, true, 0);

        assert!(!decision.suppress);
        assert!(decision.action.is_none());
    }

    fn event(state: &mut HotkeyState, key: u16, down: bool) -> super::HookDecision {
        event_at(state, key, down, 0)
    }

    fn event_at(state: &mut HotkeyState, key: u16, down: bool, now_ms: u64) -> super::HookDecision {
        state.process_event_at_pause_state(key, down, !down, false, now_ms * 1_000)
    }

    /// Presses the dictation chord, holds it for `held_ms` and lets go.
    fn press_dictation(state: &mut HotkeyState, at_ms: u64, held_ms: u64) -> Vec<HookAction> {
        [
            (VK_LCONTROL, true, at_ms),
            (VK_LMENU, true, at_ms),
            (VK_SPACE, true, at_ms),
            (VK_SPACE, false, at_ms + held_ms),
            (VK_LMENU, false, at_ms + held_ms + 10),
            (VK_LCONTROL, false, at_ms + held_ms + 20),
        ]
        .into_iter()
        .filter_map(|(key, down, now_ms)| event_at(state, key, down, now_ms).action)
        .collect()
    }

    fn tapping_state() -> HotkeyState {
        HotkeyState {
            tap_to_record: true,
            ..HotkeyState::default()
        }
    }

    #[test]
    fn a_tap_records_until_the_next_press() {
        let mut state = tapping_state();
        let started = press_dictation(&mut state, 0, 120);
        assert!(matches!(
            started.as_slice(),
            [HookAction::DictationStarted { gesture_id: 1 }]
        ));

        // Ordinary typing in between belongs to the application, Space too.
        for key in [u16::from(b'A'), VK_SPACE] {
            for down in [true, false] {
                let typed = event_at(&mut state, key, down, 4_000);
                assert!(!typed.suppress);
                assert!(typed.action.is_none());
            }
        }

        let ended = press_dictation(&mut state, 9_000, 900);
        assert!(matches!(
            ended.as_slice(),
            [HookAction::DictationEnded {
                gesture_id: 1,
                reason: EndReason::PressedAgain,
            }]
        ));
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn a_hold_still_ends_on_release() {
        let mut state = tapping_state();
        let actions = press_dictation(&mut state, 0, 301);
        assert!(matches!(
            actions.as_slice(),
            [
                HookAction::DictationStarted { gesture_id: 1 },
                HookAction::DictationEnded {
                    gesture_id: 1,
                    reason: EndReason::TriggerReleased,
                }
            ]
        ));
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn a_tap_ends_at_once_when_only_holding_records() {
        let mut state = HotkeyState::default();
        assert_eq!(press_dictation(&mut state, 0, 50).len(), 2);
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn a_tap_that_drops_the_modifier_first_never_types_the_trigger() {
        let mut state = tapping_state();
        event_at(&mut state, VK_LCONTROL, true, 0);
        event_at(&mut state, VK_LMENU, true, 0);
        event_at(&mut state, VK_SPACE, true, 0);
        assert!(
            event_at(&mut state, VK_LCONTROL, false, 90)
                .action
                .is_none()
        );
        assert!(event_at(&mut state, VK_SPACE, true, 500).suppress);
        assert!(event_at(&mut state, VK_SPACE, false, 520).suppress);
        assert!(!event_at(&mut state, VK_LMENU, false, 530).suppress);
        assert!(!event_at(&mut state, VK_SPACE, true, 900).suppress);
    }

    #[test]
    fn the_second_press_ends_the_recording_while_paused() {
        let mut state = tapping_state();
        press_dictation(&mut state, 0, 100);
        for key in [VK_LCONTROL, VK_LMENU] {
            state.process_event_at_pause_state(key, true, false, true, 2_000_000);
        }
        let end = state.process_event_at_pause_state(VK_SPACE, true, false, true, 2_000_000);
        assert!(end.suppress);
        assert!(matches!(
            end.action,
            Some(HookAction::DictationEnded { .. })
        ));
    }

    #[test]
    fn a_recording_that_ended_by_itself_leaves_the_next_press_free() {
        let mut state = tapping_state();
        press_dictation(&mut state, 0, 100);
        state.close(1);
        assert_eq!(state.gesture, GestureState::Idle);
        assert!(matches!(
            press_dictation(&mut state, 5_000, 100).as_slice(),
            [HookAction::DictationStarted { gesture_id: 2 }]
        ));
        // A late word about the finished recording leaves the new one alone.
        state.close(1);
        assert!(matches!(
            state.gesture,
            GestureState::HandsFree { gesture_id: 2, .. }
        ));
    }

    #[test]
    fn a_recording_refused_during_the_tap_never_goes_hands_free() {
        let mut state = tapping_state();
        for key in [VK_LCONTROL, VK_LMENU, VK_SPACE] {
            event_at(&mut state, key, true, 0);
        }
        state.close(1);
        let end = event_at(&mut state, VK_SPACE, false, 80);
        assert!(matches!(
            end.action,
            Some(HookAction::DictationEnded { .. })
        ));
    }

    #[test]
    fn a_hands_free_recording_survives_lost_key_events() {
        let mut state = tapping_state();
        for key in [VK_LCONTROL, VK_LMENU, VK_SPACE] {
            event_at(&mut state, key, true, 0);
        }
        event_at(&mut state, VK_SPACE, false, 80);
        assert!(state.reconcile(PhysicalKeys::default()).is_none());
        assert_eq!(
            state.gesture,
            GestureState::HandsFree {
                gesture_id: 1,
                keys_released: true
            }
        );
    }

    fn gesture_id(action: Option<HookAction>) -> Option<u64> {
        match action {
            Some(
                HookAction::DictationStarted { gesture_id }
                | HookAction::DictationEnded { gesture_id, .. },
            ) => Some(gesture_id),
            _ => None,
        }
    }

    #[test]
    fn control_alt_space_emits_exactly_one_begin_and_end() {
        let mut state = HotkeyState::default();
        assert!(!event(&mut state, VK_LCONTROL, true).suppress);
        assert!(!event(&mut state, VK_LMENU, true).suppress);

        let begin = event(&mut state, VK_SPACE, true);
        assert!(begin.suppress);
        assert!(matches!(
            begin.action,
            Some(HookAction::DictationStarted { .. })
        ));
        let session = gesture_id(begin.action);

        for _ in 0..500 {
            let repeat = event(&mut state, VK_SPACE, true);
            assert!(repeat.suppress);
            assert!(repeat.action.is_none());
        }

        let end = event(&mut state, VK_SPACE, false);
        assert!(end.suppress);
        assert_eq!(gesture_id(end.action), session);
        assert!(matches!(
            end.action,
            Some(HookAction::DictationEnded {
                reason: EndReason::TriggerReleased,
                ..
            })
        ));
        assert!(matches!(state.gesture, GestureState::Draining { .. }));

        assert!(!event(&mut state, VK_LCONTROL, false).suppress);
        assert!(!event(&mut state, VK_LMENU, false).suppress);
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn releasing_modifier_first_ends_and_drains_trigger() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        let begin = event(&mut state, VK_SPACE, true);
        let session = gesture_id(begin.action);

        let end = event(&mut state, VK_LCONTROL, false);
        assert!(!end.suppress);
        assert_eq!(gesture_id(end.action), session);
        assert!(matches!(
            end.action,
            Some(HookAction::DictationEnded {
                reason: EndReason::RequiredModifierReleased,
                ..
            })
        ));

        assert!(event(&mut state, VK_SPACE, true).suppress);
        assert!(!event(&mut state, VK_LMENU, false).suppress);
        assert!(event(&mut state, VK_SPACE, false).suppress);
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn modifier_repress_during_draining_never_restarts() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        event(&mut state, VK_SPACE, true);
        assert!(event(&mut state, VK_LMENU, false).action.is_some());
        assert!(!event(&mut state, VK_LMENU, true).suppress);
        assert!(event(&mut state, VK_SPACE, true).action.is_none());
        assert!(event(&mut state, VK_SPACE, false).suppress);
        assert!(!event(&mut state, VK_LCONTROL, false).suppress);
        assert!(!event(&mut state, VK_LMENU, false).suppress);
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn quick_tap_is_one_complete_gesture() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        let begin = event(&mut state, VK_SPACE, true);
        let end = event(&mut state, VK_SPACE, false);
        assert!(begin.action.is_some());
        assert_eq!(gesture_id(begin.action), gesture_id(end.action));
    }

    #[test]
    fn right_alt_or_right_control_never_activates_the_dictation_chord() {
        for (control, alt) in [(VK_LCONTROL, VK_RMENU), (VK_RCONTROL, VK_LMENU)] {
            let mut state = HotkeyState::default();
            event(&mut state, control, true);
            event(&mut state, alt, true);
            let space = event(&mut state, VK_SPACE, true);
            assert!(!space.suppress);
            assert!(space.action.is_none());
        }
    }

    #[test]
    fn command_keys_emit_once_and_are_suppressed_until_release() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_F, VK_K, VK_V};

        let cases = [
            (VK_V, HookAction::InsertLastRequested),
            (
                VK_F,
                HookAction::SelectionRequested {
                    intent: TextActionIntent::Translate,
                    shortcut: HotkeySpec::control_alt(VK_F),
                },
            ),
            (
                VK_K,
                HookAction::SelectionRequested {
                    intent: TextActionIntent::CorrectLayout,
                    shortcut: HotkeySpec::control_alt(VK_K),
                },
            ),
        ];
        for (key, expected) in cases {
            let mut state = HotkeyState::default();
            state.bindings.translate.enabled = true;
            event(&mut state, VK_LCONTROL, true);
            event(&mut state, VK_LMENU, true);
            let first = event(&mut state, key, true);
            assert!(first.suppress);
            assert_eq!(first.action, Some(expected));
            let repeat = event(&mut state, key, true);
            assert!(repeat.suppress);
            assert!(repeat.action.is_none());
            let release = event(&mut state, key, false);
            assert!(release.suppress);
            assert!(release.action.is_none());
        }
    }

    #[test]
    fn a_disabled_command_is_not_resurrected_by_the_hook_fallback() {
        let mut state = HotkeyState::default();
        state.bindings.correct_layout.enabled = false;
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);

        let key = event(&mut state, VK_K, true);

        assert!(!key.suppress);
        assert!(key.action.is_none());
    }

    #[test]
    fn registered_commands_are_owned_by_wm_hotkey_instead_of_the_hook() {
        let mut state = HotkeyState::default();
        state.bindings.insert_last.spec.modifiers.alt = false;
        state.bindings.insert_last.spec.modifiers.shift = true;
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LSHIFT, true);
        let decision = event(&mut state, VK_V, true);
        assert!(!decision.suppress);
        assert!(decision.action.is_none());
    }

    #[test]
    fn right_control_and_left_alt_still_run_a_configured_command() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_RCONTROL, true);
        event(&mut state, VK_LMENU, true);

        let command = event(&mut state, VK_V, true);
        assert!(command.suppress);
        assert_eq!(command.action, Some(HookAction::InsertLastRequested));
    }

    #[test]
    fn altgr_can_type_the_command_key_without_triggering_or_eating_it() {
        for control in [VK_LCONTROL, VK_RCONTROL] {
            let mut state = HotkeyState::default();
            event(&mut state, control, true);
            event(&mut state, VK_RMENU, true);
            let decision = event(&mut state, VK_V, true);
            assert!(!decision.suppress);
            assert!(decision.action.is_none());
        }
    }

    #[test]
    fn pause_blocks_hook_commands_except_the_resume_chord() {
        let mut state = HotkeyState::default();
        let pause_key = state.bindings.pause_resume.spec.virtual_key;
        state.process_event_at_pause_state(VK_LCONTROL, true, false, true, 0);
        state.process_event_at_pause_state(VK_LMENU, true, false, true, 0);
        let blocked = state.process_event_at_pause_state(VK_V, true, false, true, 0);
        assert!(!blocked.suppress);
        assert!(blocked.action.is_none());
        let resume = state.process_event_at_pause_state(pause_key, true, false, true, 0);
        assert!(resume.suppress);
        assert_eq!(resume.action, Some(HookAction::PauseToggled));
    }

    #[test]
    fn registered_hotkey_ids_map_to_the_expected_commands() {
        assert_eq!(
            registered_hotkey_action(HOTKEY_ID_CORRECT_LAYOUT),
            Some(HookAction::SelectionRequested {
                intent: TextActionIntent::CorrectLayout,
                shortcut: HotkeySpec::control_alt(VK_K),
            })
        );
        assert_eq!(
            registered_hotkey_action(HOTKEY_ID_INSERT_LAST),
            Some(HookAction::InsertLastRequested)
        );
        assert_eq!(
            registered_hotkey_action(HOTKEY_ID_TRANSLATE),
            Some(HookAction::SelectionRequested {
                intent: TextActionIntent::Translate,
                shortcut: HotkeySpec::control_alt(VK_F),
            })
        );
        assert_eq!(
            registered_hotkey_action(super::HOTKEY_ID_PAUSE_RESUME),
            Some(HookAction::PauseToggled)
        );
        assert_eq!(registered_hotkey_action(i32::MAX), None);
    }

    #[test]
    fn extra_shift_or_windows_prevents_activation() {
        for extra in [VK_LSHIFT, VK_LWIN] {
            let mut state = HotkeyState::default();
            event(&mut state, VK_LCONTROL, true);
            event(&mut state, VK_LMENU, true);
            event(&mut state, extra, true);
            let space = event(&mut state, VK_SPACE, true);
            assert!(!space.suppress);
            assert!(space.action.is_none());
        }
    }

    #[test]
    fn space_without_exact_chord_is_untouched() {
        let mut state = HotkeyState::default();
        let down = event(&mut state, VK_SPACE, true);
        let up = event(&mut state, VK_SPACE, false);
        assert!(!down.suppress);
        assert!(!up.suppress);
        assert!(down.action.is_none());
        assert!(up.action.is_none());
    }

    #[test]
    fn duplicate_key_up_never_emits_duplicate_end() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        event(&mut state, VK_SPACE, true);
        assert!(event(&mut state, VK_SPACE, false).action.is_some());
        assert!(event(&mut state, VK_SPACE, false).action.is_none());
    }

    #[test]
    fn reconciliation_ends_a_gesture_after_events_were_lost() {
        let mut state = HotkeyState::default();
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        let begin = event(&mut state, VK_SPACE, true);
        let expected_id = gesture_id(begin.action);

        let recovered = state.reconcile(PhysicalKeys::default());
        assert_eq!(gesture_id(recovered), expected_id);
        assert!(matches!(
            recovered,
            Some(HookAction::DictationEnded {
                reason: EndReason::TriggerReleased,
                ..
            })
        ));
        assert_eq!(state.gesture, GestureState::Idle);
    }

    #[test]
    fn a_trigger_held_through_the_recovery_types_nothing() {
        let mut state = HotkeyState::default();
        press(&mut state, 0);
        event_at(&mut state, VK_LCONTROL, false, 500);
        event_at(&mut state, VK_LMENU, false, 510);
        assert!(state.recover(900_000).is_none());
        assert_eq!(state.gesture, GestureState::Idle);
        for at in [930, 960, 1_400] {
            assert!(event_at(&mut state, VK_SPACE, true, at).suppress);
        }
        assert!(event_at(&mut state, VK_SPACE, false, 1_420).suppress);
        // The next press is the user's own.
        assert!(!event_at(&mut state, VK_SPACE, true, 1_500).suppress);
        assert!(!event_at(&mut state, VK_SPACE, false, 1_520).suppress);

        // A release that really was lost: a later press is a new one.
        press(&mut state, 2_000);
        assert!(state.recover(3_000_000).is_some());
        assert!(!event_at(&mut state, VK_SPACE, true, 9_000).suppress);
        event_at(&mut state, VK_SPACE, false, 9_010);

        // And the shortcut works at once.
        press(&mut state, 10_000);
        assert!(state.recover(10_500_000).is_some());
        let again = press(&mut state, 10_600);
        assert!(matches!(
            again.action,
            Some(HookAction::DictationStarted { .. })
        ));
    }

    fn press(state: &mut HotkeyState, at_ms: u64) -> super::HookDecision {
        event_at(state, VK_LCONTROL, true, at_ms);
        event_at(state, VK_LMENU, true, at_ms);
        event_at(state, VK_SPACE, true, at_ms)
    }

    #[test]
    fn a_lost_release_is_recognized_only_when_every_modifier_is_up() {
        let mut state = HotkeyState::default();
        let spec = state.bindings.dictate.spec;
        assert!(!state.gesture.holds_keys());
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);
        event(&mut state, VK_SPACE, true);
        assert!(state.gesture.holds_keys());

        // The swallowed trigger reads as up while the chord is still held.
        let mut held = PhysicalKeys::default();
        held.set(VK_LCONTROL, true, false);
        held.set(VK_LMENU, true, false);
        assert!(!super::lost_release(spec, &held));
        held.set(VK_LMENU, false, true);
        assert!(!super::lost_release(spec, &held));
        held.set(VK_LCONTROL, false, true);
        assert!(super::lost_release(spec, &held));

        // A shortcut without modifiers leaves no evidence to act on.
        let mut bare = spec;
        bare.modifiers = rust_protocol::HotkeyModifiers {
            control: false,
            alt: false,
            shift: false,
            windows: false,
        };
        assert!(!super::lost_release(bare, &PhysicalKeys::default()));
    }

    #[test]
    fn injected_events_are_classified_without_becoming_physical() {
        assert_eq!(
            classify_event(LLKHF_INJECTED, SYNTHETIC_MARKER),
            EventOrigin::OwnInjected
        );
        assert_eq!(
            classify_event(LLKHF_INJECTED, 0x1234),
            EventOrigin::ForeignInjected
        );
        assert_eq!(classify_event(0, 0), EventOrigin::Physical);
    }

    #[test]
    fn foreign_injection_remains_distinguishable_from_owned_injection() {
        assert_eq!(
            classify_event(LLKHF_INJECTED, 0x1234),
            EventOrigin::ForeignInjected
        );
    }

    #[test]
    fn selection_release_checks_the_configured_trigger_and_modifiers() {
        let shortcut = HotkeySpec {
            modifiers: rust_protocol::HotkeyModifiers {
                control: true,
                alt: false,
                shift: true,
                windows: false,
            },
            virtual_key: u16::from(b'X'),
        };
        let mask = selection_modifier_mask(shortcut) | super::INPUT_SELECTION_TRIGGER;
        assert_ne!(super::selection_input_mask(INPUT_K, true) & mask, 0);
        assert_ne!(
            super::selection_input_mask(super::INPUT_SHIFT, false) & mask,
            0
        );
        assert_eq!(super::selection_input_mask(INPUT_K, false) & mask, 0);
        assert_eq!(super::selection_input_mask(INPUT_ALT, false) & mask, 0);
    }

    #[test]
    fn os_registered_selection_queues_its_exact_shortcut() {
        let backend = FakeRegistrationBackend::default();
        let mut registered = RegisteredHotkeys::dormant_with_backend(Box::new(backend)).unwrap();
        let mut bindings = HotkeyBindings::default();
        let shortcut = HotkeySpec {
            modifiers: rust_protocol::HotkeyModifiers {
                control: true,
                alt: false,
                shift: true,
                windows: false,
            },
            virtual_key: u16::from(b'X'),
        };
        bindings.translate.spec = shortcut;
        bindings.translate.enabled = true;
        registered.apply(bindings).unwrap();

        let (_, id, _) = registered
            .registrations
            .iter()
            .find(|(action, _, _)| *action == HotkeyAction::Translate)
            .copied()
            .unwrap();
        assert_eq!(
            registered
                .action_for_message(id, super::registered_hotkey_combination(shortcut) as isize,),
            Some((HotkeyAction::Translate, shortcut))
        );
        assert_eq!(
            super::hook_action_for(HotkeyAction::Translate, shortcut),
            HookAction::SelectionRequested {
                intent: TextActionIntent::Translate,
                shortcut,
            }
        );
    }

    #[test]
    fn an_old_registered_message_cannot_activate_a_reused_id() {
        let backend = FakeRegistrationBackend::default();
        let mut registered = RegisteredHotkeys::dormant_with_backend(Box::new(backend)).unwrap();
        let mut bindings = HotkeyBindings::default();
        bindings.translate.enabled = true;
        bindings.translate.spec.modifiers.alt = false;
        bindings.translate.spec.modifiers.shift = true;
        bindings.translate.spec.virtual_key = u16::from(b'X');
        let old_shortcut = bindings.translate.spec;
        registered.apply(bindings.clone()).unwrap();
        let original_id = registered
            .registrations
            .iter()
            .find(|(action, _, _)| *action == HotkeyAction::Translate)
            .unwrap()
            .1;

        for key in [b'Y', b'Z'] {
            bindings.translate.spec.virtual_key = u16::from(key);
            registered.apply(bindings.clone()).unwrap();
        }

        let old_combination = super::registered_hotkey_combination(old_shortcut) as isize;
        let new_combination =
            super::registered_hotkey_combination(bindings.translate.spec) as isize;
        assert_eq!(
            registered.action_for_message(original_id, old_combination),
            None
        );
        assert_eq!(
            registered.action_for_message(original_id, new_combination),
            Some((HotkeyAction::Translate, bindings.translate.spec))
        );
    }

    #[test]
    fn hook_selection_queues_its_exact_rebound_trigger() {
        let mut state = HotkeyState::default();
        let shortcut = HotkeySpec::control_alt(u16::from(b'X'));
        state.bindings.translate.spec = shortcut;
        state.bindings.translate.enabled = true;
        event(&mut state, VK_LCONTROL, true);
        event(&mut state, VK_LMENU, true);

        let decision = event(&mut state, shortcut.virtual_key, true);
        assert!(decision.suppress);
        assert_eq!(
            decision.action,
            Some(HookAction::SelectionRequested {
                intent: TextActionIntent::Translate,
                shortcut,
            })
        );
    }

    #[test]
    fn a_suppressed_trigger_requires_release_evidence() {
        let mut saw_async_press = false;
        assert!(!super::selection_trigger_may_reconcile(
            true,
            false,
            &mut saw_async_press
        ));
        assert!(super::selection_trigger_may_reconcile(
            true,
            true,
            &mut saw_async_press
        ));
        assert!(super::selection_trigger_may_reconcile(
            true,
            false,
            &mut saw_async_press
        ));
        assert!(super::selection_trigger_may_reconcile(
            false, false, &mut false
        ));
    }

    #[test]
    fn release_wait_reconciles_until_a_late_modifier_release_is_stable() {
        let chord = INPUT_CONTROL | INPUT_ALT | INPUT_F;
        let input = Cell::new(chord);
        let last_change = Cell::new(monotonic_us());
        let samples = Cell::new(0_u32);

        let released = wait_for_mask_clear_using(
            chord,
            Duration::from_millis(300),
            Duration::from_millis(10),
            || input.get(),
            || last_change.get(),
            || {
                let next = samples.get() + 1;
                samples.set(next);
                if next < 3 { chord } else { 0 }
            },
            |sampled| {
                let previous = input.get();
                let reconciled = (previous & !chord) | (sampled & chord);
                if reconciled != previous {
                    input.set(reconciled);
                    last_change.set(monotonic_us());
                }
            },
        );

        assert!(released);
        assert!(samples.get() >= 3);
        assert_eq!(input.get() & chord, 0);
    }
}
