use rust_protocol::{ScreenRect, TargetSnapshot};
use std::{
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

use crate::{
    clipboard::{self, ClipboardCaptureMethod},
    inject, target,
    uia_selection::{self, PendingSelection, SelectionError, SelectionOutcome},
};

/// Key presses reach the field one by one, so a long dictation is selected
/// only where the accessibility search can do it at once.
const MAX_KEYBOARD_SELECTION: usize = 1_000;
const MIN_KEYBOARD_SELECTION: usize = 8;
const MAX_UNANSWERED_COPIES: u32 = 3;
const SEARCHED_SELECTION_SETTLES: Duration = Duration::from_millis(500);
const KEYBOARD_SELECTION_SETTLES: Duration = Duration::from_millis(2_500);
const SELECTION_POLL: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMethod {
    UiAutomation,
    WindowMessage,
    Shortcut(target::SelectionCopyShortcut),
}

#[derive(Debug, PartialEq, Eq)]
pub struct CapturedSelection {
    pub text: String,
    pub selection_rect: Option<ScreenRect>,
    pub method: CaptureMethod,
    pub uia_ms: Option<u64>,
    pub clipboard_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UiaCapture {
    Captured(CapturedSelection),
    ClipboardFallback { uia_ms: Option<u64> },
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("selected text is protected")]
    Protected,
    #[error(transparent)]
    Clipboard(#[from] clipboard::ClipboardError),
}

impl CaptureError {
    /// A window without a selection copies nothing, so no text arrives.
    pub const fn is_empty_selection(&self) -> bool {
        matches!(
            self,
            Self::Clipboard(
                clipboard::ClipboardError::NoText | clipboard::ClipboardError::CopyTimeout
            )
        )
    }
}

pub fn capture(target: TargetSnapshot) -> Result<CapturedSelection, CaptureError> {
    let pending_uia = uia_selection::begin_selected_text(target);
    match await_uia_capture(target, pending_uia)? {
        UiaCapture::Captured(captured) => Ok(captured),
        UiaCapture::ClipboardFallback { uia_ms } => capture_clipboard_after_release(target, uia_ms),
    }
}

pub fn begin_uia_capture(target: TargetSnapshot) -> Result<PendingSelection, SelectionError> {
    uia_selection::begin_selected_text(target)
}

pub fn await_uia_capture(
    target: TargetSnapshot,
    pending_uia: Result<PendingSelection, SelectionError>,
) -> Result<UiaCapture, CaptureError> {
    verify_capture_focus(target)?;

    let had_pending_uia = pending_uia.is_ok();
    let uia_attempt = match pending_uia {
        Ok(pending) => pending.wait(),
        Err(error) => uia_selection::TimedSelectionAttempt {
            elapsed_ms: 0,
            result: Err(error),
        },
    };
    let uia_ms = had_pending_uia.then_some(uia_attempt.elapsed_ms);
    match uia_attempt.result {
        Ok(SelectionOutcome::Text {
            text,
            selection_rect,
        }) if !text.is_empty() => {
            verify_capture_focus(target)?;
            crate::diagnostic_line(&format!(
                "uia_selection target_pid={} result=success chars={} elapsed_ms={}",
                target.process_id,
                text.chars().count(),
                uia_attempt.elapsed_ms,
            ));
            return Ok(UiaCapture::Captured(CapturedSelection {
                text,
                selection_rect,
                method: CaptureMethod::UiAutomation,
                uia_ms,
                clipboard_ms: None,
            }));
        }
        Ok(SelectionOutcome::Protected) => {
            crate::diagnostic_line(&format!(
                "uia_selection target_pid={} result=protected",
                target.process_id
            ));
            return Err(CaptureError::Protected);
        }
        Ok(SelectionOutcome::Text { .. }) | Ok(SelectionOutcome::Unavailable) => {
            crate::diagnostic_line(&format!(
                "uia_selection target_pid={} result=unavailable fallback=clipboard",
                target.process_id
            ));
        }
        Err(error) => {
            crate::diagnostic_line(&format!(
                "uia_selection target_pid={} result=failed error={error} fallback=clipboard",
                target.process_id
            ));
        }
    }

    Ok(UiaCapture::ClipboardFallback { uia_ms })
}

pub fn capture_clipboard_after_release(
    target: TargetSnapshot,
    uia_ms: Option<u64>,
) -> Result<CapturedSelection, CaptureError> {
    verify_capture_focus(target)?;
    let shortcut = target::selection_copy_shortcut(target);
    let clipboard_started = Instant::now();
    let captured = clipboard::capture_selection(
        target,
        || inject::copy_message(target).map_err(copy_error),
        || {
            let shortcut = shortcut.ok_or(clipboard::ClipboardError::NoText)?;
            inject::copy_shortcut(target, shortcut).map_err(copy_error)
        },
    )?;
    verify_capture_focus(target)?;
    let clipboard_ms = clipboard_started
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    let method = match captured.method {
        ClipboardCaptureMethod::WindowMessage => CaptureMethod::WindowMessage,
        ClipboardCaptureMethod::Shortcut => {
            CaptureMethod::Shortcut(shortcut.ok_or(clipboard::ClipboardError::NoText)?)
        }
    };
    Ok(CapturedSelection {
        text: captured.text,
        selection_rect: None,
        method,
        uia_ms,
        clipboard_ms: Some(clipboard_ms),
    })
}

/// The selection to rewrite after `await_uia_capture` saw none.
///
/// A field whose text can be searched has really no selection, so the last
/// dictation is selected there. Other fields may still have a selection that
/// only the clipboard shows. Without one, the arrow keys select the dictation.
pub fn capture_for_rewrite(
    target: TargetSnapshot,
    uia_ms: Option<u64>,
    inserted: Option<&str>,
) -> Result<CapturedSelection, CaptureError> {
    let inserted = inserted.filter(|_| !target::is_terminal_target(target));
    let mut searched = false;
    if let Some(inserted) = inserted {
        verify_capture_focus(target)?;
        match select_by_messages(target, inserted) {
            Search::Unsupported => {}
            Search::Selected(captured) => return Ok(captured),
            // The field was searched, so the slower ways cannot find more.
            Search::NotFound => return capture_clipboard_after_release(target, uia_ms),
        }
        match select_by_search(target, inserted) {
            Search::Selected(captured) => return Ok(captured),
            Search::NotFound => searched = true,
            Search::Unsupported => {}
        }
    }
    let captured = capture_clipboard_after_release(target, uia_ms);
    let selected = captured
        .as_ref()
        .is_ok_and(|captured| !captured.text.trim().is_empty() && !is_whole_line_copy(captured));
    if selected || searched {
        return captured;
    }
    match inserted.and_then(|inserted| select_by_keyboard(target, inserted)) {
        Some(dictation) => Ok(dictation),
        None => captured,
    }
}

/// Whether the field still has exactly this selection. The user may have typed
/// or clicked somewhere while the model was working.
pub fn still_selected(target: TargetSnapshot, expected: &str) -> bool {
    capture(target)
        .or_else(|error| match error {
            // Another program held the clipboard for a moment.
            CaptureError::Clipboard(clipboard::ClipboardError::Busy) => capture(target),
            error => Err(error),
        })
        .is_ok_and(|captured| !is_whole_line_copy(&captured) && same_text(&captured.text, expected))
}

enum Search {
    Selected(CapturedSelection),
    NotFound,
    Unsupported,
}

/// Classic edit fields answer window messages at once.
fn select_by_messages(target: TargetSnapshot, inserted: &str) -> Search {
    let wanted = inserted.trim_end();
    let answer = inject::select_in_native_edit(target, wanted);
    if !matches!(answer, Ok(inject::NativeSearch::Unsupported)) {
        crate::diagnostic_line(&format!(
            "last_dictation target_pid={} method=messages result={answer:?}",
            target.process_id
        ));
    }
    match answer {
        Ok(inject::NativeSearch::Selected) => Search::Selected(CapturedSelection {
            text: wanted.to_owned(),
            selection_rect: None,
            method: CaptureMethod::WindowMessage,
            uia_ms: None,
            clipboard_ms: None,
        }),
        Ok(inject::NativeSearch::NotFound) => Search::NotFound,
        Ok(inject::NativeSearch::Unsupported) | Err(_) => Search::Unsupported,
    }
}

fn select_by_search(target: TargetSnapshot, inserted: &str) -> Search {
    let wanted = inserted.trim_end();
    if wanted.is_empty() {
        return Search::Unsupported;
    }
    let started = Instant::now();
    let answer = uia_selection::begin_selecting_text(target, wanted.to_owned())
        .and_then(|pending| pending.wait().result);
    let mut selection = match answer {
        Ok(SelectionOutcome::Text {
            text,
            selection_rect,
        }) => (text, selection_rect),
        Ok(SelectionOutcome::Unavailable | SelectionOutcome::Protected) | Err(_) => {
            return Search::Unsupported;
        }
    };
    // A browser applies the new selection in another process, a moment later.
    while !same_text(&selection.0, wanted) {
        if started.elapsed() >= SEARCHED_SELECTION_SETTLES {
            crate::diagnostic_line(&format!(
                "last_dictation target_pid={} method=search result=not_found",
                target.process_id
            ));
            return Search::NotFound;
        }
        thread::sleep(SELECTION_POLL);
        if let Ok(SelectionOutcome::Text {
            text,
            selection_rect,
        }) = uia_selection::begin_selected_text(target).and_then(|pending| pending.wait().result)
        {
            selection = (text, selection_rect);
        }
    }
    let uia_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    crate::diagnostic_line(&format!(
        "last_dictation target_pid={} method=search result=selected elapsed_ms={uia_ms}",
        target.process_id
    ));
    Search::Selected(CapturedSelection {
        text: wanted.to_owned(),
        selection_rect: selection.1,
        method: CaptureMethod::UiAutomation,
        uia_ms: Some(uia_ms),
        clipboard_ms: None,
    })
}

fn select_by_keyboard(target: TargetSnapshot, inserted: &str) -> Option<CapturedSelection> {
    // Only the programs that are known to be plain text applications. An
    // unknown window can hold an integrated terminal.
    if target::selection_copy_shortcut(target) != Some(target::SelectionCopyShortcut::ControlC) {
        return None;
    }
    let characters = inserted.chars().count();
    // The keys select a number of characters. A short dictation is also the
    // end of other words, and nothing shows here what stands before it.
    if inserted.trim().chars().count() < MIN_KEYBOARD_SELECTION
        || characters > MAX_KEYBOARD_SELECTION
        || inserted.contains(['\n', '\r'])
    {
        return None;
    }
    let started = Instant::now();
    if let Err(error) = inject::select_left(target, characters) {
        crate::diagnostic_line(&format!(
            "last_dictation target_pid={} method=keyboard result=failed error={error}",
            target.process_id
        ));
        return None;
    }
    let mut unanswered = 0;
    let selected = loop {
        thread::sleep(SELECTION_POLL);
        let captured = capture(target).ok();
        match &captured {
            Some(captured) if same_text(&captured.text, inserted) => break true,
            Some(_) => unanswered = 0,
            // Every attempt presses Ctrl+C in the program.
            None if unanswered == MAX_UNANSWERED_COPIES => break false,
            None => unanswered += 1,
        }
        // The keys are still arriving while the selection is the end of the
        // dictation. Anything else is other text.
        let arriving = captured
            .as_ref()
            .is_none_or(|captured| ends_with_text(inserted, &captured.text));
        if !arriving || started.elapsed() >= KEYBOARD_SELECTION_SETTLES {
            break false;
        }
    };
    crate::diagnostic_line(&format!(
        "last_dictation target_pid={} method=keyboard result={} elapsed_ms={}",
        target.process_id,
        if selected { "selected" } else { "not_found" },
        started.elapsed().as_millis()
    ));
    if !selected {
        // Also when no copy arrived: the program may have selected the text
        // all the same, and the next key would replace it.
        let _ = inject::collapse_selection(target);
        return None;
    }
    Some(CapturedSelection {
        text: inserted.to_owned(),
        selection_rect: None,
        method: CaptureMethod::Shortcut(target::SelectionCopyShortcut::ControlC),
        uia_ms: None,
        clipboard_ms: None,
    })
}

/// Some editors copy the whole line when nothing is selected.
fn is_whole_line_copy(captured: &CapturedSelection) -> bool {
    matches!(captured.method, CaptureMethod::Shortcut(_))
        && captured
            .text
            .strip_suffix('\n')
            .is_some_and(|line| !line.contains('\n'))
}

/// The same text as another program returns it: line ends and the space that
/// a web page keeps at the end of a line differ.
fn same_text(left: &str, right: &str) -> bool {
    comparable(left).trim_end() == comparable(right).trim_end()
}

fn ends_with_text(text: &str, end: &str) -> bool {
    comparable(text).ends_with(&comparable(end))
}

fn comparable(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{a0}', " ")
}

fn verify_capture_focus(target: TargetSnapshot) -> Result<(), CaptureError> {
    match target::checked_text_focus(target) {
        Ok(_) => Ok(()),
        Err(inject::InjectionError::Protected) => Err(CaptureError::Protected),
        Err(_) => Err(clipboard::ClipboardError::TargetChanged.into()),
    }
}

fn copy_error(error: inject::InjectionError) -> clipboard::ClipboardError {
    match error {
        inject::InjectionError::TargetChanged => clipboard::ClipboardError::TargetChanged,
        inject::InjectionError::Protected => clipboard::ClipboardError::Protected,
        _ => clipboard::ClipboardError::InvalidData,
    }
}

#[cfg(test)]
mod tests {
    use super::{CaptureMethod, CapturedSelection, ends_with_text, is_whole_line_copy, same_text};
    use crate::target::SelectionCopyShortcut;

    #[test]
    fn a_selection_is_compared_without_the_differences_other_programs_make() {
        assert!(same_text("Hello there.\u{a0}", "Hello there. "));
        assert!(same_text("one\r\ntwo", "one\ntwo"));
        assert!(!same_text("Hello there", "Hello there."));
        assert!(!same_text("hello there.", "Hello there."));
        assert!(ends_with_text("Hello there. ", "there.\u{a0}"));
        assert!(!ends_with_text("Hello there. ", "I said there. "));
    }

    #[test]
    fn a_copied_line_without_a_selection_is_not_a_selection() {
        let captured = |text: &str, method| CapturedSelection {
            text: text.to_owned(),
            selection_rect: None,
            method,
            uia_ms: None,
            clipboard_ms: None,
        };
        let copied = CaptureMethod::Shortcut(SelectionCopyShortcut::ControlC);
        assert!(is_whole_line_copy(&captured("let a = 1;\r\n", copied)));
        assert!(!is_whole_line_copy(&captured("let a = 1;", copied)));
        assert!(!is_whole_line_copy(&captured("one\ntwo\n", copied)));
        assert!(!is_whole_line_copy(&captured(
            "a line\n",
            CaptureMethod::UiAutomation
        )));
    }
}
