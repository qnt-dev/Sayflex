use rust_protocol::{InsertionDelivery, InsertionMethod, TargetSnapshot, UiaFocusSnapshot};

use std::time::{Duration, Instant};

use crate::{clipboard, inject, target, uia_selection, wezterm};

#[derive(Clone, Copy)]
pub(crate) enum DeliveryMode {
    Automatic,
    Manual,
    ClipboardSmoke { verify_uia: bool },
}

impl DeliveryMode {
    /// Whether the text is typed rather than pasted. A paste arrives whole;
    /// typed text shows up letter by letter in browsers and in programs built
    /// on them. A command line shows typed text at once, and a paste there can
    /// ask questions or run lines, so dictation keeps typing into it.
    fn types_the_text(self, avoid_clipboard: bool, terminal: bool) -> bool {
        match self {
            Self::Automatic => avoid_clipboard || terminal,
            Self::Manual => avoid_clipboard,
            Self::ClipboardSmoke { .. } => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryReceipt {
    pub method: InsertionMethod,
    pub delivery: InsertionDelivery,
    pub clipboard_receipt: Option<clipboard::ClipboardPasteReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryFailureState {
    NotDelivered,
    Superseded,
    Ambiguous,
}

#[derive(Debug)]
pub struct DeliveryFailure {
    pub method: InsertionMethod,
    /// Where it stopped: `precheck` (before any route was tried) or the route.
    pub stage: &'static str,
    pub state: DeliveryFailureState,
    pub recovery_code: Option<&'static str>,
    pub message: String,
}

/// How long a target that lost the foreground may take to get it back before
/// the insertion is given up. A notification, a tooltip or a menu of another
/// program can take the foreground for a moment; the user has not left.
const FOREGROUND_RETURN_GRACE: Duration = Duration::from_millis(450);

/// The user's choice between pasting and typing.
static AVOID_CLIPBOARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_avoid_clipboard(avoid: bool) {
    AVOID_CLIPBOARD.store(avoid, std::sync::atomic::Ordering::Release);
}

fn avoids_clipboard() -> bool {
    AVOID_CLIPBOARD.load(std::sync::atomic::Ordering::Acquire)
}
const FOREGROUND_RETURN_POLL: Duration = Duration::from_millis(25);

/// Routes one immutable payload by target capability. A route is attempted at
/// most once. In particular, an ambiguous specialized-adapter result is never
/// followed by a second transport, because doing so can duplicate text.
///
/// `on_dispatched` runs once the paste command has reached the target and
/// before the clipboard transaction waits for its acknowledgement.
pub(crate) fn deliver(
    clipboard_host: &mut clipboard::ClipboardPasteHost,
    target_snapshot: TargetSnapshot,
    payload: &str,
    mode: DeliveryMode,
    on_dispatched: &mut dyn FnMut(),
) -> Result<DeliveryReceipt, DeliveryFailure> {
    let _transaction =
        clipboard::begin_clipboard_transaction().map_err(|error| DeliveryFailure {
            method: InsertionMethod::ClipboardTransaction,
            stage: "precheck",
            state: DeliveryFailureState::NotDelivered,
            recovery_code: None,
            message: error.to_string(),
        })?;
    // Protection checks are mandatory for every route, including test routes
    // that disable UIA acknowledgement. Unknown UIA remains compatible.
    //
    // Only the same top-level window counts as the target coming back. A
    // different window of the same program may be a different conversation,
    // so it is never accepted here.
    let (target_snapshot, initial_focus) =
        initial_insertion_focus(target_snapshot, mode).map_err(|error| {
            let mut failure = injection_failure(InsertionMethod::NativeEditMessage, error);
            failure.stage = "precheck";
            failure
        })?;
    let force_clipboard_transaction = matches!(mode, DeliveryMode::ClipboardSmoke { .. });

    if !force_clipboard_transaction && target::is_wezterm_target(target_snapshot) {
        return wezterm::send_text(target_snapshot, payload)
            .map(|()| DeliveryReceipt {
                method: InsertionMethod::WezTermCli,
                delivery: InsertionDelivery::Committed,
                clipboard_receipt: None,
            })
            .map_err(|error| DeliveryFailure {
                method: InsertionMethod::WezTermCli,
                stage: "wezterm",
                state: if error.delivery_is_ambiguous() {
                    DeliveryFailureState::Ambiguous
                } else if error.target_was_superseded() {
                    DeliveryFailureState::Superseded
                } else {
                    DeliveryFailureState::NotDelivered
                },
                recovery_code: None,
                message: error.to_string(),
            });
    }

    match if force_clipboard_transaction {
        Ok(false)
    } else {
        inject::insert_native_edit(target_snapshot, initial_focus.native, payload, false)
    } {
        Ok(true) => {
            return Ok(DeliveryReceipt {
                method: InsertionMethod::NativeEditMessage,
                delivery: InsertionDelivery::Committed,
                clipboard_receipt: None,
            });
        }
        Ok(false) => {}
        Err(error) => {
            let mut failure = injection_failure(InsertionMethod::NativeEditMessage, error);
            failure.stage = "native_edit";
            return Err(failure);
        }
    }

    let use_unicode = mode.types_the_text(
        avoids_clipboard(),
        target::is_terminal_target(target_snapshot),
    );
    if !force_clipboard_transaction {
        let method = if use_unicode {
            InsertionMethod::UnicodeInput
        } else {
            InsertionMethod::ClipboardTransaction
        };
        require_fallback_editable(&initial_focus.uia)
            .map_err(|error| injection_failure(method, error))?;
    }

    if use_unicode {
        return type_payload(target_snapshot, &initial_focus, payload, on_dispatched);
    }

    let paste_focus = inject::check_paste_target_responsive(target_snapshot, initial_focus.native)
        .map_err(|error| {
            let mut failure = injection_failure(InsertionMethod::ClipboardTransaction, error);
            failure.stage = "precheck";
            failure
        })?;
    let shortcut = target::paste_shortcut(target_snapshot);
    // UIA text is an optional acknowledgement channel. A positive protected
    // result is a terminal denial independently of that optional text.
    let verification_disabled_for_smoke =
        matches!(mode, DeliveryMode::ClipboardSmoke { verify_uia: false });
    let mut last_observation = Instant::now() - Duration::from_millis(75);
    let pasted = clipboard::dispatch_paste(
        clipboard_host,
        // The same grace as the precheck at every check of this route: on
        // 2026-10-24 one instant without the target in front cancelled a paste
        // into a window that never changed, and the notice said it had.
        || target_is_foreground_with_grace(target_snapshot),
        |baseline| {
            if last_observation.elapsed() < Duration::from_millis(60) {
                return false;
            }
            last_observation = Instant::now();
            if inject::verify_paste_focus(target_snapshot, paste_focus).is_err() {
                return false;
            }
            let verified_text = observed_focused_text(target_snapshot)
                .ok()
                .is_some_and(|current| uia_verified_insertion(baseline, &current, payload));
            verified_text && inject::verify_paste_focus(target_snapshot, paste_focus).is_ok()
        },
        // The user may have gone to another window by now.
        || inject::handles_messages(target_snapshot, paste_focus),
        || {
            // Refresh the witness and protection after the clipboard snapshot.
            // Probe the destination last, since reading UIA can itself take time.
            let refreshed_focus =
                ensure_insertion_allowed_with_grace(target_snapshot, paste_focus, FocusRead::Text)
                    .map_err(clipboard_precheck_error)?;
            if refreshed_focus.native != paste_focus {
                return Err(clipboard::ClipboardError::TargetChanged);
            }
            let baseline = refreshed_focus.uia;
            if !force_clipboard_transaction {
                require_fallback_editable(&baseline).map_err(clipboard_precheck_error)?;
            }
            validate_uia_dispatch_focus(&initial_focus.uia, &baseline, false)
                .map_err(clipboard_precheck_error)?;
            let checked_focus = inject::check_paste_target_responsive(target_snapshot, paste_focus)
                .map_err(clipboard_precheck_error)?;
            if checked_focus != paste_focus {
                return Err(clipboard::ClipboardError::TargetChanged);
            }
            Ok((!verification_disabled_for_smoke
                && baseline.runtime_id.is_some()
                && baseline.text.is_some())
            .then_some(baseline))
        },
        |dispatch_allowed| {
            inject::paste_shortcut(target_snapshot, shortcut, paste_focus, dispatch_allowed)
                .map_err(|error| match error {
                    inject::InjectionError::TargetChanged => {
                        clipboard::ClipboardError::TargetChanged
                    }
                    inject::InjectionError::ClipboardSuperseded => {
                        clipboard::ClipboardError::Superseded
                    }
                    inject::InjectionError::Protected => clipboard::ClipboardError::Protected,
                    inject::InjectionError::Partial { sent, .. } if sent != 0 => {
                        // SendInput reports a count, not a per-key receipt.
                        // Allow time for an already queued paste to read the payload.
                        clipboard::ClipboardError::DeliveryUnconfirmed
                    }
                    _ => clipboard::ClipboardError::Paste,
                })
        },
        on_dispatched,
        target_snapshot,
        paste_focus,
        payload,
    );
    if let Err(error) = &pasted
        && matches!(mode, DeliveryMode::Automatic)
        && clipboard_was_unusable(error)
    {
        crate::diagnostic_line(&format!("insertion fallback=typing error={error}"));
        return type_payload(target_snapshot, &initial_focus, payload, on_dispatched);
    }
    pasted
        .map(|receipt| {
            let delivery = match receipt.disposition {
                clipboard::ClipboardPasteDisposition::VerifiedAndRestored
                | clipboard::ClipboardPasteDisposition::VerifiedAndSuperseded
                | clipboard::ClipboardPasteDisposition::VerifiedRestoreFailed => {
                    InsertionDelivery::Verified
                }
                clipboard::ClipboardPasteDisposition::PayloadReadAndRestored
                | clipboard::ClipboardPasteDisposition::PayloadReadAndSuperseded
                | clipboard::ClipboardPasteDisposition::PayloadReadRestoreFailed => {
                    InsertionDelivery::PayloadRead
                }
                clipboard::ClipboardPasteDisposition::DispatchedUnverifiedAndRestored
                | clipboard::ClipboardPasteDisposition::DispatchedUnverifiedAndKept => {
                    InsertionDelivery::Dispatched
                }
            };
            DeliveryReceipt {
                method: InsertionMethod::ClipboardTransaction,
                delivery,
                clipboard_receipt: Some(receipt),
            }
        })
        .map_err(|error| DeliveryFailure {
            method: InsertionMethod::ClipboardTransaction,
            stage: "clipboard",
            state: match error {
                clipboard::ClipboardError::DeliveryUnconfirmed => DeliveryFailureState::Ambiguous,
                clipboard::ClipboardError::TargetChanged
                | clipboard::ClipboardError::Superseded => DeliveryFailureState::Superseded,
                clipboard::ClipboardError::Protected
                | clipboard::ClipboardError::Paste
                | clipboard::ClipboardError::Busy
                | clipboard::ClipboardError::Allocation
                | clipboard::ClipboardError::NoText
                | clipboard::ClipboardError::CopyTimeout
                | clipboard::ClipboardError::InvalidData
                | clipboard::ClipboardError::Ole(_) => DeliveryFailureState::NotDelivered,
            },
            recovery_code: None,
            message: error.to_string(),
        })
}

/// Types one line without the clipboard.
fn type_payload(
    target_snapshot: TargetSnapshot,
    initial_focus: &InsertionFocus,
    payload: &str,
    on_dispatched: &mut dyn FnMut(),
) -> Result<DeliveryReceipt, DeliveryFailure> {
    // Keep the first known UIA field bound to the dispatch. A target that
    // offered no identity at precheck still has its native focus guard.
    inject::type_text(
        target_snapshot,
        initial_focus.native,
        payload,
        initial_focus.uia.windows_terminal_input,
        || {
            if initial_focus.uia.runtime_id.is_some() {
                let current =
                    observed_focused_text_result(uia_selection::focused_identity(target_snapshot))?;
                require_fallback_editable(&current)?;
                validate_uia_dispatch_focus(&initial_focus.uia, &current, true)?;
            }
            Ok(())
        },
    )
    .map(|()| {
        on_dispatched();
        DeliveryReceipt {
            method: InsertionMethod::UnicodeInput,
            delivery: InsertionDelivery::Dispatched,
            clipboard_receipt: None,
        }
    })
    .map_err(|error| {
        let no_keys_sent = matches!(error, inject::InjectionError::Partial { sent: 0, .. });
        let mut failure = injection_failure(InsertionMethod::UnicodeInput, error);
        if no_keys_sent {
            failure.state = DeliveryFailureState::NotDelivered;
        }
        failure.stage = "unicode_input";
        failure
    })
}

/// The clipboard could not be saved or written, and no key was sent. Another
/// program may hold it, or it holds something that cannot be saved.
fn clipboard_was_unusable(error: &clipboard::ClipboardError) -> bool {
    matches!(
        error,
        clipboard::ClipboardError::Busy
            | clipboard::ClipboardError::Allocation
            | clipboard::ClipboardError::InvalidData
            | clipboard::ClipboardError::Ole(_)
    )
}

fn require_fallback_editable(
    focus: &uia_selection::FocusedTextObservation,
) -> Result<(), inject::InjectionError> {
    if focus.known_non_editable {
        return Err(inject::InjectionError::ReadOnly);
    }
    Ok(())
}

fn clipboard_precheck_error(error: inject::InjectionError) -> clipboard::ClipboardError {
    match error {
        inject::InjectionError::Protected => clipboard::ClipboardError::Protected,
        inject::InjectionError::TargetChanged => clipboard::ClipboardError::TargetChanged,
        _ => clipboard::ClipboardError::Paste,
    }
}

fn observed_focused_text(
    target: TargetSnapshot,
) -> Result<uia_selection::FocusedTextObservation, inject::InjectionError> {
    observed_focused_text_result(uia_selection::focused_text(target))
}

fn observed_focused_text_result(
    observation: Result<uia_selection::FocusedTextOutcome, uia_selection::SelectionError>,
) -> Result<uia_selection::FocusedTextObservation, inject::InjectionError> {
    match observation {
        Ok(uia_selection::FocusedTextOutcome::Observed(observed)) => Ok(observed),
        Ok(uia_selection::FocusedTextOutcome::Protected) => Err(inject::InjectionError::Protected),
        Ok(uia_selection::FocusedTextOutcome::TargetChanged) => {
            Err(inject::InjectionError::TargetChanged)
        }
        Ok(uia_selection::FocusedTextOutcome::Unavailable) | Err(_) => {
            Ok(uia_selection::FocusedTextObservation::default())
        }
    }
}

/// Like [`ensure_insertion_allowed`], but lets the same top-level window
/// take the foreground back within a short grace period. Another window,
/// even of the same program, never qualifies.
fn ensure_insertion_allowed_with_grace(
    target: TargetSnapshot,
    mut known_focus: u64,
    read: FocusRead,
) -> Result<InsertionFocus, inject::InjectionError> {
    ensure_with_grace(
        || check_insertion_focus(target, &mut known_focus, read),
        || inject::is_foreground(target),
        FOREGROUND_RETURN_GRACE,
        FOREGROUND_RETURN_POLL,
    )
}

/// Whether the target is in front now, or the same top-level window takes the
/// foreground back within [`FOREGROUND_RETURN_GRACE`].
fn target_is_foreground_with_grace(target: TargetSnapshot) -> bool {
    holds_within_grace(
        || inject::is_foreground(target),
        FOREGROUND_RETURN_GRACE,
        FOREGROUND_RETURN_POLL,
    )
}

fn holds_within_grace(
    mut condition: impl FnMut() -> bool,
    grace: Duration,
    poll: Duration,
) -> bool {
    if condition() {
        return true;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        std::thread::sleep(poll);
        if condition() {
            return true;
        }
    }
    false
}

fn ensure_with_grace<T>(
    mut check: impl FnMut() -> Result<T, inject::InjectionError>,
    mut target_is_foreground: impl FnMut() -> bool,
    grace: Duration,
    poll: Duration,
) -> Result<T, inject::InjectionError> {
    match check() {
        Err(inject::InjectionError::TargetChanged) => {}
        other => return other,
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        std::thread::sleep(poll);
        if target_is_foreground() {
            return check();
        }
    }
    Err(inject::InjectionError::TargetChanged)
}

pub(crate) fn ensure_insertion_allowed(
    target: TargetSnapshot,
) -> Result<uia_selection::FocusedTextObservation, inject::InjectionError> {
    let mut known_focus = 0;
    check_insertion_focus(target, &mut known_focus, FocusRead::Text).map(|focus| focus.uia)
}

/// How much of the focused field a check has to read.
#[derive(Clone, Copy)]
enum FocusRead {
    Identity,
    Text,
}

struct InsertionFocus {
    native: u64,
    uia: uia_selection::FocusedTextObservation,
}

fn initial_insertion_focus(
    target_snapshot: TargetSnapshot,
    mode: DeliveryMode,
) -> Result<(TargetSnapshot, InsertionFocus), inject::InjectionError> {
    // The text itself is read later, and only by the route that compares it.
    // A long document took part of the time the identity needs.
    let initial = ensure_insertion_allowed_with_grace(target_snapshot, 0, FocusRead::Identity);
    match initial {
        Ok(focus) => Ok((target_snapshot, focus)),
        Err(inject::InjectionError::TargetChanged)
            if matches!(mode, DeliveryMode::Automatic)
                && inject::is_foreground(target_snapshot)
                && target::is_browser_target(target_snapshot) =>
        {
            let current = target::capture_target();
            let refreshed = refresh_browser_child(target_snapshot, current)?;
            // The browser may replace its host window while the editor's
            // accessibility identity stays the same. Require that original
            // identity again before using the refreshed child for dispatch.
            let focus = check_insertion_focus(refreshed, &mut 0, FocusRead::Identity)?;
            crate::diagnostic_line("insertion focus=browser_rechecked editor=verified");
            Ok((refreshed, focus))
        }
        Err(error) => Err(error),
    }
}

fn refresh_browser_child(
    original: TargetSnapshot,
    current: TargetSnapshot,
) -> Result<TargetSnapshot, inject::InjectionError> {
    if original.window_handle != current.window_handle
        || original.process_id != current.process_id
        || original.thread_id != current.thread_id
        || !matches!(original.uia_focus, Some(UiaFocusSnapshot::Element(_)))
        || original.focused_window_handle.is_none()
        || current.focused_window_handle.is_none()
    {
        return Err(inject::InjectionError::TargetChanged);
    }
    Ok(TargetSnapshot {
        focused_window_handle: current.focused_window_handle,
        ..original
    })
}

fn check_insertion_focus(
    target: TargetSnapshot,
    known_focus: &mut u64,
    read: FocusRead,
) -> Result<InsertionFocus, inject::InjectionError> {
    let expected = match target.uia_focus {
        Some(UiaFocusSnapshot::Changed) => {
            crate::diagnostic_line("insertion focus=recording_target_invalidated");
            return Err(inject::InjectionError::TargetChanged);
        }
        Some(UiaFocusSnapshot::Protected) => return Err(inject::InjectionError::Protected),
        Some(UiaFocusSnapshot::Element(fingerprint)) => Some(fingerprint),
        None => None,
    };
    let focus = ensure_insertion_allowed_using(
        known_focus,
        || inject::ensure_target_not_protected(target),
        || match read {
            FocusRead::Identity => uia_selection::focused_identity(target),
            FocusRead::Text => uia_selection::focused_text(target),
        },
    )?;
    verify_recorded_uia_focus(expected, focus.uia.runtime_id.as_deref())?;
    Ok(focus)
}

fn verify_recorded_uia_focus(
    expected: Option<[u8; 16]>,
    observed: Option<&[i32]>,
) -> Result<(), inject::InjectionError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let observed = observed.ok_or(inject::InjectionError::TargetUnavailable)?;
    if uia_selection::focus_fingerprint(observed) != expected {
        crate::diagnostic_line("insertion focus=recorded_editor_mismatch");
        return Err(inject::InjectionError::TargetChanged);
    }
    Ok(())
}

fn ensure_insertion_allowed_using(
    known_focus: &mut u64,
    mut native_focus: impl FnMut() -> Result<u64, inject::InjectionError>,
    observe: impl FnOnce() -> Result<uia_selection::FocusedTextOutcome, uia_selection::SelectionError>,
) -> Result<InsertionFocus, inject::InjectionError> {
    let before = native_focus()?;
    inject::verify_known_focus(*known_focus, before)?;
    // Keep the first known HWND if the same top-level window must be retried.
    *known_focus = before;
    let observed = observed_focused_text_result(observe())?;
    let after = native_focus()?;
    if before != after {
        crate::diagnostic_line("insertion focus=native_child_changed_during_probe");
        return Err(inject::InjectionError::TargetChanged);
    }
    Ok(InsertionFocus {
        native: after,
        uia: observed,
    })
}

fn injection_failure(method: InsertionMethod, error: inject::InjectionError) -> DeliveryFailure {
    DeliveryFailure {
        method,
        stage: "route",
        state: match error {
            inject::InjectionError::Protected
            | inject::InjectionError::PhysicalModifiersHeld
            | inject::InjectionError::ReadOnly
            | inject::InjectionError::TargetUnavailable
            | inject::InjectionError::MultilineTyping
            | inject::InjectionError::TerminalControlCharacters
            | inject::InjectionError::ShortcutUnavailable => DeliveryFailureState::NotDelivered,
            inject::InjectionError::TargetChanged | inject::InjectionError::ClipboardSuperseded => {
                DeliveryFailureState::Superseded
            }
            inject::InjectionError::Partial { .. } | inject::InjectionError::ForegroundLost => {
                DeliveryFailureState::Ambiguous
            }
        },
        recovery_code: matches!(error, inject::InjectionError::MultilineTyping)
            .then_some("insert_multiline_requires_copy"),
        message: error.to_string(),
    }
}

fn validate_uia_dispatch_focus(
    initial: &uia_selection::FocusedTextObservation,
    current: &uia_selection::FocusedTextObservation,
    require_identity: bool,
) -> Result<(), inject::InjectionError> {
    match (initial.runtime_id.as_deref(), current.runtime_id.as_deref()) {
        (Some(initial_id), Some(current_id)) if initial_id != current_id => {
            return Err(inject::InjectionError::TargetChanged);
        }
        (None, _) | (_, None) if require_identity || initial.windows_terminal_input => {
            return Err(inject::InjectionError::TargetUnavailable);
        }
        _ => {}
    }
    if initial.windows_terminal_input && !current.windows_terminal_input {
        return Err(inject::InjectionError::TargetUnavailable);
    }
    Ok(())
}

fn uia_verified_insertion(
    baseline: &uia_selection::FocusedTextObservation,
    current: &uia_selection::FocusedTextObservation,
    payload: &str,
) -> bool {
    baseline.runtime_id.is_some()
        && baseline.runtime_id == current.runtime_id
        && baseline
            .text
            .as_deref()
            .zip(current.text.as_deref())
            .is_some_and(|(before, after)| payload_was_inserted(before, after, payload))
}

fn payload_was_inserted(baseline: &str, current: &str, payload: &str) -> bool {
    // Editors store spaces and line breaks in their own way: a space at the
    // end is trimmed, one next to other text becomes a no-break space, and a
    // new paragraph reads as nothing, one break or two. Everything else must
    // appear once more, exactly as it was sent.
    let normalize = |value: &str| {
        value
            .chars()
            .filter(|character| {
                !character.is_whitespace()
                    && !matches!(character, '\u{200b}' | '\u{feff}' | '\u{fffc}')
            })
            .collect::<String>()
    };
    let current = normalize(current);
    let payload = normalize(payload);
    if payload.is_empty() {
        return false;
    }
    let before_count = normalize(baseline).matches(&payload).count();
    current.matches(&payload).count() > before_count
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_insertion_allowed_using, ensure_with_grace, holds_within_grace,
        observed_focused_text_result, payload_was_inserted,
    };
    use crate::inject::InjectionError;
    use crate::uia_selection::{FocusedTextOutcome, SelectionError};
    use std::{cell::Cell, time::Duration};

    #[test]
    fn protected_uia_cannot_become_an_unverified_paste() {
        let mut delivered = false;
        let result = observed_focused_text_result(Ok(FocusedTextOutcome::Protected)).map(|_| {
            delivered = true;
        });
        assert!(result.is_err());
        assert!(!delivered);
    }

    #[test]
    fn unavailable_uia_and_provider_errors_keep_compatibility_fallback() {
        for observation in [
            Ok(FocusedTextOutcome::Unavailable),
            Err(SelectionError::Timeout),
        ] {
            assert_eq!(
                observed_focused_text_result(observation).unwrap(),
                crate::uia_selection::FocusedTextObservation::default()
            );
        }
    }

    #[test]
    fn a_native_password_blocks_before_uia_or_any_delivery_adapter() {
        let mut delivered = false;
        let result = ensure_insertion_allowed_using(
            &mut 0,
            || Err(InjectionError::Protected),
            || panic!("positive native protection must deny immediately"),
        )
        .map(|_| delivered = true);
        assert!(matches!(result, Err(InjectionError::Protected)));
        assert!(!delivered);
    }

    #[test]
    fn a_password_discovered_at_dispatch_recheck_cannot_reach_paste() {
        let mut checks = 0;
        let mut delivered = false;
        let result = ensure_insertion_allowed_using(
            &mut 0,
            || {
                checks += 1;
                if checks == 1 {
                    Ok(10)
                } else {
                    Err(InjectionError::Protected)
                }
            },
            || Ok(FocusedTextOutcome::Unavailable),
        )
        .map(|_| delivered = true);
        assert!(matches!(result, Err(InjectionError::Protected)));
        assert!(!delivered);
    }

    #[test]
    fn changing_native_focus_during_the_provider_read_cancels_delivery() {
        let mut focus = 10;
        let result = ensure_insertion_allowed_using(
            &mut 0,
            || {
                focus += 1;
                Ok(focus)
            },
            || {
                Ok(FocusedTextOutcome::Observed(
                    crate::uia_selection::FocusedTextObservation {
                        runtime_id: Some(vec![1]),
                        text: Some("old editor".to_owned()),
                        ..Default::default()
                    },
                ))
            },
        );
        assert!(matches!(result, Err(InjectionError::TargetChanged)));
    }

    #[test]
    fn known_native_focus_survives_the_precheck_without_uia_identity() {
        let focus = ensure_insertion_allowed_using(
            &mut 0,
            || Ok(10),
            || Ok(FocusedTextOutcome::Unavailable),
        )
        .unwrap();
        assert!(focus.uia.runtime_id.is_none());
        assert!(crate::inject::verify_known_focus(focus.native, 10).is_ok());
        for changed in [11, 0] {
            assert!(matches!(
                crate::inject::verify_known_focus(focus.native, changed),
                Err(InjectionError::TargetChanged)
            ));
        }
    }

    #[test]
    fn unknown_initial_native_focus_leaves_the_route_eligible() {
        let focus = ensure_insertion_allowed_using(
            &mut 0,
            || Ok(0),
            || Ok(FocusedTextOutcome::Unavailable),
        )
        .unwrap();
        assert!(crate::inject::verify_known_focus(focus.native, 0).is_ok());
        assert!(crate::inject::verify_known_focus(focus.native, 10).is_ok());
    }

    #[test]
    fn focus_retry_cannot_adopt_another_known_native_field() {
        let mut known_focus = 0;
        let mut native_reads = [Ok(10), Err(InjectionError::TargetChanged)].into_iter();
        let first = ensure_insertion_allowed_using(
            &mut known_focus,
            || native_reads.next().unwrap(),
            || Ok(FocusedTextOutcome::Unavailable),
        );
        assert!(matches!(first, Err(InjectionError::TargetChanged)));
        assert_eq!(known_focus, 10);
        let retry = ensure_insertion_allowed_using(
            &mut known_focus,
            || Ok(11),
            || panic!("a different native field must be rejected before UIA"),
        );
        assert!(matches!(retry, Err(InjectionError::TargetChanged)));
        let retry_original = ensure_insertion_allowed_using(
            &mut known_focus,
            || Ok(10),
            || Ok(FocusedTextOutcome::Unavailable),
        );
        assert!(retry_original.is_ok());
    }

    #[test]
    fn a_dictation_is_pasted_whole_unless_the_user_or_a_terminal_wants_it_typed() {
        use super::DeliveryMode;

        assert!(!DeliveryMode::Automatic.types_the_text(false, false));
        assert!(DeliveryMode::Automatic.types_the_text(true, false));
        assert!(DeliveryMode::Automatic.types_the_text(false, true));
        for terminal in [false, true] {
            assert!(!DeliveryMode::Manual.types_the_text(false, terminal));
            assert!(DeliveryMode::Manual.types_the_text(true, terminal));
            assert!(
                !DeliveryMode::ClipboardSmoke { verify_uia: false }.types_the_text(true, terminal)
            );
        }
    }

    #[test]
    fn typing_takes_over_only_when_no_paste_was_sent() {
        use super::clipboard_was_unusable;
        use crate::clipboard::ClipboardError;

        assert!(clipboard_was_unusable(&ClipboardError::Busy));
        assert!(clipboard_was_unusable(&ClipboardError::InvalidData));
        // A second way after one of these could insert the text twice, or into
        // a place where it does not belong.
        for error in [
            ClipboardError::DeliveryUnconfirmed,
            ClipboardError::TargetChanged,
            ClipboardError::Superseded,
            ClipboardError::Protected,
            ClipboardError::Paste,
        ] {
            assert!(!clipboard_was_unusable(&error), "{error}");
        }
    }

    #[test]
    fn multiline_unicode_refusal_can_open_the_recovery_card() {
        let failure = super::injection_failure(
            rust_protocol::InsertionMethod::UnicodeInput,
            InjectionError::MultilineTyping,
        );

        assert_eq!(failure.state, super::DeliveryFailureState::NotDelivered);
        assert_eq!(
            failure.recovery_code,
            Some("insert_multiline_requires_copy")
        );
    }

    #[test]
    fn generic_insertion_blocks_known_non_editable_focus_only() {
        let unknown = crate::uia_selection::FocusedTextObservation::default();
        assert!(super::require_fallback_editable(&unknown).is_ok());

        let read_only = crate::uia_selection::FocusedTextObservation {
            known_non_editable: true,
            ..Default::default()
        };
        let error = super::require_fallback_editable(&read_only).unwrap_err();
        assert!(matches!(error, InjectionError::ReadOnly));
        assert_eq!(
            super::injection_failure(rust_protocol::InsertionMethod::UnicodeInput, error).state,
            super::DeliveryFailureState::NotDelivered
        );
    }

    #[test]
    fn changing_uia_focus_under_the_same_native_window_cancels_dispatch() {
        use crate::uia_selection::FocusedTextObservation;

        let focus = |id: Option<i32>| FocusedTextObservation {
            runtime_id: id.map(|id| vec![id]),
            ..Default::default()
        };
        assert!(matches!(
            super::validate_uia_dispatch_focus(&focus(Some(1)), &focus(Some(2)), false),
            Err(InjectionError::TargetChanged)
        ));
        assert!(super::validate_uia_dispatch_focus(&focus(Some(1)), &focus(Some(1)), true).is_ok());
        assert!(super::validate_uia_dispatch_focus(&focus(Some(1)), &focus(None), false).is_ok());
        assert!(super::validate_uia_dispatch_focus(&focus(None), &focus(Some(2)), false).is_ok());
        assert!(matches!(
            super::validate_uia_dispatch_focus(&focus(Some(1)), &focus(None), true),
            Err(InjectionError::TargetUnavailable)
        ));
    }

    #[test]
    fn windows_terminal_dispatch_requires_the_same_observed_terminal_surface() {
        use crate::uia_selection::FocusedTextObservation;

        let initial = FocusedTextObservation {
            runtime_id: Some(vec![1]),
            windows_terminal_input: true,
            ..Default::default()
        };
        for require_identity in [true, false] {
            let lost_identity = FocusedTextObservation {
                windows_terminal_input: true,
                ..Default::default()
            };
            let lost_capability = FocusedTextObservation {
                runtime_id: Some(vec![1]),
                ..Default::default()
            };
            assert!(
                super::validate_uia_dispatch_focus(&initial, &initial, require_identity).is_ok()
            );
            for current in [lost_identity, lost_capability] {
                assert!(matches!(
                    super::validate_uia_dispatch_focus(&initial, &current, require_identity),
                    Err(InjectionError::TargetUnavailable)
                ));
            }
        }
    }

    #[test]
    fn dictation_checks_the_recorded_element_even_with_the_same_native_window() {
        let original = [42, 17, 1];
        let fingerprint = Some(crate::uia_selection::focus_fingerprint(&original));
        assert!(super::verify_recorded_uia_focus(fingerprint, Some(&original)).is_ok());
        assert!(matches!(
            super::verify_recorded_uia_focus(fingerprint, Some(&[42, 17, 2])),
            Err(InjectionError::TargetChanged)
        ));
        assert!(matches!(
            super::verify_recorded_uia_focus(fingerprint, None),
            Err(InjectionError::TargetUnavailable)
        ));
        assert!(super::verify_recorded_uia_focus(None, Some(&[42, 17, 2])).is_ok());
        assert!(super::verify_recorded_uia_focus(None, None).is_ok());
    }

    #[test]
    fn browser_retry_refreshes_only_the_child_and_keeps_the_recorded_editor() {
        use rust_protocol::{TargetSnapshot, UiaFocusSnapshot};

        let editor = [42, 17, 1];
        let fingerprint = crate::uia_selection::focus_fingerprint(&editor);
        let recorded = TargetSnapshot {
            window_handle: 1,
            process_id: 2,
            thread_id: 3,
            focused_window_handle: Some(4),
            uia_focus: Some(UiaFocusSnapshot::Element(fingerprint)),
            ..Default::default()
        };
        let current = TargetSnapshot {
            focused_window_handle: Some(5),
            uia_focus: None,
            ..recorded
        };
        let refreshed = super::refresh_browser_child(recorded, current).unwrap();
        assert_eq!(refreshed.focused_window_handle, Some(5));
        assert_eq!(refreshed.uia_focus, recorded.uia_focus);
        assert!(super::verify_recorded_uia_focus(Some(fingerprint), Some(&editor)).is_ok());
        assert!(super::verify_recorded_uia_focus(Some(fingerprint), Some(&[42, 17, 2])).is_err());

        for other in [
            TargetSnapshot {
                window_handle: 6,
                ..current
            },
            TargetSnapshot {
                process_id: 6,
                ..current
            },
            TargetSnapshot {
                thread_id: 6,
                ..current
            },
        ] {
            assert!(super::refresh_browser_child(recorded, other).is_err());
        }
        for uia_focus in [
            None,
            Some(UiaFocusSnapshot::Changed),
            Some(UiaFocusSnapshot::Protected),
        ] {
            assert!(
                super::refresh_browser_child(
                    TargetSnapshot {
                        uia_focus,
                        ..recorded
                    },
                    current
                )
                .is_err()
            );
        }
    }

    #[test]
    fn an_initial_uia_denial_is_kept_until_insertion() {
        let changed = rust_protocol::TargetSnapshot {
            uia_focus: Some(rust_protocol::UiaFocusSnapshot::Changed),
            ..Default::default()
        };
        assert!(matches!(
            super::check_insertion_focus(changed, &mut 0, super::FocusRead::Text),
            Err(InjectionError::TargetChanged)
        ));
        let protected = rust_protocol::TargetSnapshot {
            uia_focus: Some(rust_protocol::UiaFocusSnapshot::Protected),
            ..Default::default()
        };
        assert!(matches!(
            super::check_insertion_focus(protected, &mut 0, super::FocusRead::Text),
            Err(InjectionError::Protected)
        ));
    }

    #[test]
    fn verification_requires_the_same_known_uia_focus() {
        let baseline = crate::uia_selection::FocusedTextObservation {
            runtime_id: Some(vec![1]),
            text: Some("before".to_owned()),
            ..Default::default()
        };
        for (runtime_id, expected) in [(Some(vec![1]), true), (Some(vec![2]), false), (None, false)]
        {
            let current = crate::uia_selection::FocusedTextObservation {
                runtime_id,
                text: Some("before hello".to_owned()),
                ..Default::default()
            };
            assert_eq!(
                super::uia_verified_insertion(&baseline, &current, "hello"),
                expected
            );
        }
    }

    #[test]
    fn verification_requires_one_new_exact_payload_occurrence() {
        assert!(payload_was_inserted("before", "before hello", "hello"));
        assert!(!payload_was_inserted(
            "hello before",
            "hello before",
            "hello"
        ));
        assert!(payload_was_inserted(
            "hello before",
            "hello before hello",
            "hello"
        ));
    }

    #[test]
    fn verification_normalizes_windows_line_endings() {
        assert!(payload_was_inserted(
            "prefix",
            "prefix\r\nline one\r\nline two",
            "line one\nline two"
        ));
    }

    #[test]
    fn verification_does_not_depend_on_provider_visible_trailing_space() {
        assert!(payload_was_inserted(
            "prefix",
            "prefix dictated text",
            "dictated text "
        ));
    }

    #[test]
    fn verification_knows_the_spaces_and_paragraphs_of_rich_editors() {
        assert!(payload_was_inserted(
            "First.",
            "First.\u{a0}one two\u{200b}\n\nthree",
            " one two\nthree"
        ));
        assert!(!payload_was_inserted("First.", "First. one", "one two"));
        assert!(!payload_was_inserted("First.", "First. ", " "));
    }

    #[test]
    fn the_same_window_coming_back_within_the_grace_period_is_accepted() {
        let checks = Cell::new(0);
        let polls = Cell::new(0);
        let result = ensure_with_grace(
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    Err(InjectionError::TargetChanged)
                } else {
                    Ok("baseline")
                }
            },
            || {
                polls.set(polls.get() + 1);
                polls.get() >= 2
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        );
        assert!(matches!(result, Ok("baseline")));
        assert_eq!(checks.get(), 2, "the full check runs again before delivery");
    }

    #[test]
    fn a_target_in_front_is_accepted_without_waiting() {
        let checks = Cell::new(0);
        let held = holds_within_grace(
            || {
                checks.set(checks.get() + 1);
                true
            },
            Duration::from_secs(5),
            Duration::from_secs(5),
        );
        assert!(held);
        assert_eq!(checks.get(), 1);
    }

    #[test]
    fn a_target_back_within_the_grace_period_keeps_the_paste() {
        let checks = Cell::new(0);
        let held = holds_within_grace(
            || {
                checks.set(checks.get() + 1);
                checks.get() >= 3
            },
            Duration::from_millis(200),
            Duration::from_millis(1),
        );
        assert!(held);
    }

    #[test]
    fn a_target_that_stays_away_cancels_the_paste() {
        assert!(!holds_within_grace(
            || false,
            Duration::from_millis(20),
            Duration::from_millis(1),
        ));
    }

    #[test]
    fn a_window_that_does_not_come_back_still_cancels_the_insertion() {
        let result: Result<(), InjectionError> = ensure_with_grace(
            || Err(InjectionError::TargetChanged),
            || false,
            Duration::from_millis(20),
            Duration::from_millis(1),
        );
        assert!(matches!(result, Err(InjectionError::TargetChanged)));
    }

    #[test]
    fn a_protected_field_is_never_retried() {
        let checks = Cell::new(0);
        let result: Result<(), InjectionError> = ensure_with_grace(
            || {
                checks.set(checks.get() + 1);
                Err(InjectionError::Protected)
            },
            || true,
            Duration::from_millis(50),
            Duration::from_millis(1),
        );
        assert!(matches!(result, Err(InjectionError::Protected)));
        assert_eq!(checks.get(), 1);
    }
}
