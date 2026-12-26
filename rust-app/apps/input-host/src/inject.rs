use std::{mem, thread};

use rust_protocol::TargetSnapshot;
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND},
    UI::{
        Input::KeyboardAndMouse::{
            HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX,
            MapVirtualKeyExW, SendInput, VK_C, VK_CONTROL, VK_INSERT, VK_LCONTROL, VK_LEFT,
            VK_LMENU, VK_RIGHT, VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{
            ES_PASSWORD, ES_READONLY, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW,
            GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, SMTO_ABORTIFHUNG,
            SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW, WM_COPY, WM_GETTEXT,
            WM_GETTEXTLENGTH, WM_NULL,
        },
    },
};

use crate::target::{PasteShortcut, SelectionCopyShortcut};

pub const SYNTHETIC_MARKER: usize = 0x5255_5354_564f_4943;
pub const E2E_HOTKEY_MARKER: usize = 0x514e_5446_4c45_5845;

#[derive(Debug, Error)]
pub enum InjectionError {
    #[error("insertion into a password or protected field is blocked")]
    Protected,
    #[error("the target application is no longer focused")]
    TargetChanged,
    #[error("the clipboard was superseded before dispatch")]
    ClipboardSuperseded,
    #[error("physical modifier keys are still held")]
    PhysicalModifiersHeld,
    #[error("the focused field is read-only")]
    ReadOnly,
    #[error("the target is not responding")]
    TargetUnavailable,
    #[error("typing mode cannot safely insert multiple lines into this field")]
    MultilineTyping,
    #[error("typing mode cannot send terminal control characters")]
    TerminalControlCharacters,
    #[error("the target keyboard layout could not resolve the shortcut")]
    ShortcutUnavailable,
    #[error("SendInput accepted {sent} of {expected} events (Win32 {win32})")]
    Partial {
        sent: u32,
        expected: u32,
        win32: u32,
    },
    #[error("another window came to the front while the text was being typed")]
    ForegroundLost,
}

const EM_GETSEL: u32 = 0x00b0;
const EM_SETSEL: u32 = 0x00b1;
const EM_REPLACESEL: u32 = 0x00c2;
/// A classic edit field with more text than this is left to the other routes.
const NATIVE_SEARCH_LIMIT: usize = 200_000;

/// Inserts text through the synchronous Win32 edit-control contract without
/// touching the system clipboard. Returns `Ok(false)` when the focused target
/// is not a standard Edit/RichEdit control and another adapter should be used.
pub fn insert_native_edit(
    target: TargetSnapshot,
    expected_focus: u64,
    text: &str,
    add_trailing_space: bool,
) -> Result<bool, InjectionError> {
    ensure_injection_safe()?;
    let Some(focus_window) = crate::target::checked_text_focus(target)? else {
        verify_known_focus(expected_focus, 0)?;
        return Ok(false);
    };
    let focused = focus_window as usize as u64;
    verify_known_focus(expected_focus, focused)?;
    let mut focused_process_id = 0;
    unsafe {
        GetWindowThreadProcessId(focus_window, &mut focused_process_id);
    }
    if focused_process_id != target.process_id {
        return Ok(false);
    }
    let mut class_name = [0_u16; 128];
    let copied = unsafe {
        GetClassNameW(
            focus_window,
            class_name.as_mut_ptr(),
            class_name.len() as i32,
        )
    };
    if copied <= 0 {
        return Ok(false);
    }
    let style = unsafe { GetWindowLongPtrW(focus_window, GWL_STYLE) };
    if !native_edit_supported(
        &String::from_utf16_lossy(&class_name[..copied as usize]),
        style,
    )? {
        return Ok(false);
    }
    let complete = if add_trailing_space {
        format!("{text} ")
    } else {
        text.to_owned()
    };
    let wide = complete.encode_utf16().chain([0]).collect::<Vec<_>>();
    let mut ignored = 0_usize;
    if ensure_target_not_protected(target)? != focused {
        return Err(InjectionError::TargetChanged);
    }
    // EM_REPLACESEL is a system-defined message below WM_USER, so Windows
    // marshals its UTF-16 pointer across the process boundary. The call returns
    // only after the edit control has processed the replacement.
    let delivered = unsafe {
        SendMessageTimeoutW(
            focus_window,
            EM_REPLACESEL,
            1,
            wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            250,
            &mut ignored,
        )
    };
    if delivered == 0 {
        return Err(InjectionError::Partial {
            sent: 0,
            expected: 1,
            win32: unsafe { GetLastError() },
        });
    }
    Ok(true)
}

/// What a search for the last dictation in a classic edit field found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeSearch {
    /// Not a classic editable field, or the user has selected something in it.
    Unsupported,
    NotFound,
    Selected,
}

/// Selects `wanted` in the focused Edit or RichEdit control. Many of them have
/// no searchable accessibility text, but all of them answer window messages.
pub fn select_in_native_edit(
    target: TargetSnapshot,
    wanted: &str,
) -> Result<NativeSearch, InjectionError> {
    let Some(focus) = crate::target::checked_text_focus(target)? else {
        return Ok(NativeSearch::Unsupported);
    };
    let mut process_id = 0;
    unsafe {
        GetWindowThreadProcessId(focus, &mut process_id);
    }
    let mut class_name = [0_u16; 128];
    let copied = unsafe { GetClassNameW(focus, class_name.as_mut_ptr(), class_name.len() as i32) };
    if process_id != target.process_id || copied <= 0 {
        return Ok(NativeSearch::Unsupported);
    }
    let class_name = String::from_utf16_lossy(&class_name[..copied as usize]);
    let style = unsafe { GetWindowLongPtrW(focus, GWL_STYLE) };
    if !matches!(native_edit_supported(&class_name, style), Ok(true)) {
        return Ok(NativeSearch::Unsupported);
    }
    // Every message here is below WM_USER, so Windows carries the pointers
    // across the process boundary. The buffers outlive the synchronous calls.
    let ask = |message, first: usize, second: isize| {
        let mut answer = 0_usize;
        let delivered = unsafe {
            SendMessageTimeoutW(
                focus,
                message,
                first,
                second,
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                250,
                &mut answer,
            )
        };
        (delivered != 0)
            .then_some(answer)
            .ok_or(InjectionError::TargetUnavailable)
    };
    let selection = || {
        let (mut start, mut end) = (0_u32, 0_u32);
        ask(
            EM_GETSEL,
            std::ptr::from_mut(&mut start) as usize,
            std::ptr::from_mut(&mut end) as isize,
        )
        .map(|_| (start, end))
    };
    let (start, caret) = selection()?;
    let length = ask(WM_GETTEXTLENGTH, 0, 0)?;
    if start != caret || length > NATIVE_SEARCH_LIMIT {
        return Ok(NativeSearch::Unsupported);
    }
    let mut text = vec![0_u16; length + 1];
    let read = ask(WM_GETTEXT, text.len(), text.as_mut_ptr() as isize)?;
    text.truncate(read);
    // A RichEdit counts a line break as one position and an Edit as two.
    let line_break = if class_name.to_ascii_lowercase().contains("richedit") {
        "\r"
    } else {
        "\r\n"
    };
    let Some((start, end)) = last_occurrence(&text, wanted, line_break, caret as usize) else {
        return Ok(NativeSearch::NotFound);
    };
    ask(EM_SETSEL, start, end as isize)?;
    if selection()? == (start as u32, end as u32) {
        Ok(NativeSearch::Selected)
    } else {
        ask(EM_SETSEL, caret as usize, caret as isize)?;
        Ok(NativeSearch::NotFound)
    }
}

/// Whether `text` stands alone between these two characters: a short dictation
/// also occurs inside other words.
pub(crate) fn stands_alone(before: Option<char>, text: &str, after: Option<char>) -> bool {
    let joins = |left: Option<char>, right: Option<char>| {
        left.is_some_and(char::is_alphanumeric) && right.is_some_and(char::is_alphanumeric)
    };
    !joins(before, text.chars().next()) && !joins(text.chars().next_back(), after)
}

/// The positions of `wanted` in the text of a classic edit field: the text that
/// ends at the caret, where dictated text goes, or else the only one there is.
/// Several others could be any text of the user.
fn last_occurrence(
    text: &[u16],
    wanted: &str,
    line_break: &str,
    caret: usize,
) -> Option<(usize, usize)> {
    let positions = |text: &str| {
        text.replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', line_break)
            .encode_utf16()
            .collect::<Vec<_>>()
    };
    let text = positions(&String::from_utf16_lossy(text));
    let wanted = positions(wanted);
    if wanted.is_empty() {
        return None;
    }
    let character = |units: &[u16], last: bool| {
        let text = String::from_utf16_lossy(units);
        if last {
            text.chars().next_back()
        } else {
            text.chars().next()
        }
    };
    let alone = |start: usize| {
        let (before, after) = (&text[..start], &text[start + wanted.len()..]);
        stands_alone(
            character(&before[before.len().saturating_sub(2)..], true),
            &String::from_utf16_lossy(&wanted),
            character(&after[..after.len().min(2)], false),
        )
    };
    let found = text
        .windows(wanted.len())
        .enumerate()
        .filter(|(start, part)| *part == wanted.as_slice() && alone(*start))
        .map(|(start, _)| (start, start + wanted.len()))
        .collect::<Vec<_>>();
    let caret = caret.min(text.len());
    let at_caret = |&(_, end): &(usize, usize)| {
        end <= caret
            && String::from_utf16_lossy(&text[end..caret])
                .chars()
                .all(char::is_whitespace)
    };
    found
        .iter()
        .rev()
        .copied()
        .find(at_caret)
        .or(match found.as_slice() {
            [only] => Some(*only),
            _ => None,
        })
}

pub(crate) fn is_native_edit_class(class_name: &str) -> bool {
    let normalized = class_name.to_ascii_lowercase();
    normalized == "edit"
        || normalized.contains("richedit")
        || normalized.starts_with("windowsforms10.edit.")
}

fn native_edit_supported(class_name: &str, style: isize) -> Result<bool, InjectionError> {
    if !is_native_edit_class(class_name) {
        return Ok(false);
    }
    if style & ES_PASSWORD as isize != 0 {
        return Err(InjectionError::Protected);
    }
    if style & ES_READONLY as isize != 0 {
        return Err(InjectionError::ReadOnly);
    }
    Ok(true)
}

/// Recheck the current focused native control immediately before delivery.
/// An unknown provider stays eligible; a positive password bit never does.
pub fn ensure_target_not_protected(target: TargetSnapshot) -> Result<u64, InjectionError> {
    let Some(focus_window) = crate::target::checked_text_focus(target)? else {
        return Ok(0);
    };
    let mut class_name = [0_u16; 128];
    let copied = unsafe {
        GetClassNameW(
            focus_window,
            class_name.as_mut_ptr(),
            class_name.len() as i32,
        )
    };
    if copied > 0 {
        let style = unsafe { GetWindowLongPtrW(focus_window, GWL_STYLE) };
        native_edit_supported(
            &String::from_utf16_lossy(&class_name[..copied as usize]),
            style,
        )?;
    }
    Ok(focus_window as usize as u64)
}

pub fn copy_shortcut(
    target: TargetSnapshot,
    shortcut: SelectionCopyShortcut,
) -> Result<(), InjectionError> {
    let layout = foreground_shortcut_layout(target)?;
    let dispatch = |inputs: &[INPUT]| {
        let _ = crate::target::checked_text_focus(target)?;
        send(inputs)
    };
    match shortcut {
        SelectionCopyShortcut::ControlC => send_control_shortcut(layout, VK_C, false, dispatch),
        SelectionCopyShortcut::ControlShiftC => send_control_shortcut(layout, VK_C, true, dispatch),
        SelectionCopyShortcut::ControlInsert => {
            send_control_shortcut(layout, VK_INSERT, false, dispatch)
        }
    }
}

pub fn paste_shortcut(
    target: TargetSnapshot,
    shortcut: PasteShortcut,
    paste_focus: u64,
    dispatch_allowed: impl FnOnce() -> bool,
) -> Result<(), InjectionError> {
    let layout = foreground_shortcut_layout(target)?;
    verify_paste_focus(target, paste_focus)?;
    let dispatch = |inputs: &[INPUT]| {
        verify_paste_focus(target, paste_focus)?;
        send_prepared_paste(inputs, dispatch_allowed, send)
    };
    match shortcut {
        PasteShortcut::ControlV => send_control_shortcut(layout, VK_V, false, dispatch),
        PasteShortcut::ControlShiftV => send_control_shortcut(layout, VK_V, true, dispatch),
        PasteShortcut::ShiftInsert => send_shift_shortcut(layout, VK_INSERT, dispatch),
    }
}

/// Extends the selection to the left by `characters`, as Shift+Left does.
pub fn select_left(target: TargetSnapshot, characters: usize) -> Result<(), InjectionError> {
    let layout = foreground_shortcut_layout(target)?;
    ensure_injection_safe()?;
    let release_shift = scan_code_key(layout, VK_SHIFT, true)?;
    let step = [
        scan_code_key(layout, VK_LEFT, false)?,
        scan_code_key(layout, VK_LEFT, true)?,
    ];
    let mut inputs = Vec::with_capacity(characters * step.len() + 2);
    inputs.push(scan_code_key(layout, VK_SHIFT, false)?);
    for _ in 0..characters {
        inputs.extend(step);
    }
    inputs.push(release_shift);
    let _ = crate::target::checked_text_focus(target)?;
    send(&inputs).inspect_err(|_| release_owned_keys_best_effort(&[step[1], release_shift]))
}

/// Puts the caret at the end of the selection.
pub fn collapse_selection(target: TargetSnapshot) -> Result<(), InjectionError> {
    let layout = foreground_shortcut_layout(target)?;
    ensure_injection_safe()?;
    let inputs = [
        scan_code_key(layout, VK_RIGHT, false)?,
        scan_code_key(layout, VK_RIGHT, true)?,
    ];
    let _ = crate::target::checked_text_focus(target)?;
    send(&inputs).inspect_err(|_| release_owned_keys_best_effort(&inputs[1..]))
}

fn send_prepared_paste(
    inputs: &[INPUT],
    dispatch_allowed: impl FnOnce() -> bool,
    send_inputs: impl FnOnce(&[INPUT]) -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    if !dispatch_allowed() {
        return Err(InjectionError::ClipboardSuperseded);
    }
    send_inputs(inputs)
}

fn foreground_shortcut_layout(target: TargetSnapshot) -> Result<HKL, InjectionError> {
    if !is_foreground(target) {
        return Err(InjectionError::TargetChanged);
    }
    let focused = crate::target::capture_focused_target();
    if !is_foreground(target) {
        return Err(InjectionError::TargetChanged);
    }
    let layout = focused.keyboard_layout as usize as HKL;
    if focused.thread_id == 0 || layout.is_null() {
        return Err(InjectionError::ShortcutUnavailable);
    }
    Ok(layout)
}

pub fn check_paste_target_responsive(
    target: TargetSnapshot,
    expected_focus: u64,
) -> Result<u64, InjectionError> {
    let focused = ensure_target_not_protected(target)?;
    verify_known_focus(expected_focus, focused)?;
    if !handles_messages(target, focused) {
        return Err(InjectionError::TargetUnavailable);
    }
    verify_paste_focus(target, focused)?;
    Ok(focused)
}

/// Whether the target gets to its messages now, wherever the focus is.
pub(crate) fn handles_messages(target: TargetSnapshot, focused: u64) -> bool {
    let window = if focused == 0 {
        target.window_handle
    } else {
        focused
    };
    let answers = || {
        let mut ignored = 0;
        let responded = unsafe {
            SendMessageTimeoutW(
                window as usize as HWND,
                WM_NULL,
                0,
                0,
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                250,
                &mut ignored,
            )
        };
        responded != 0
    };
    // A program that is busy for a moment gets a second chance.
    answers() || answers()
}

pub fn verify_paste_focus(target: TargetSnapshot, expected: u64) -> Result<(), InjectionError> {
    if ensure_target_not_protected(target)? != expected {
        return Err(InjectionError::TargetChanged);
    }
    Ok(())
}

/// An unknown initial HWND leaves the route's own protection checks in charge.
pub(crate) fn verify_known_focus(expected: u64, actual: u64) -> Result<(), InjectionError> {
    if expected != 0 && actual != expected {
        return Err(InjectionError::TargetChanged);
    }
    Ok(())
}

pub fn copy_message(target: TargetSnapshot) -> Result<(), InjectionError> {
    let Some(focus_window) = crate::target::checked_text_focus(target)? else {
        return Err(InjectionError::TargetChanged);
    };
    let mut ignored = 0_usize;
    // SAFETY: hwndFocus is the focused target-thread window returned above.
    // WM_COPY carries no pointer payload, and SendMessageTimeout bounds a hung
    // target to 100 ms.
    let result = unsafe {
        SendMessageTimeoutW(
            focus_window,
            WM_COPY,
            0,
            0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            100,
            &mut ignored,
        )
    };
    if result == 0 {
        // SAFETY: reads the calling thread's last-error value immediately
        // after the failed Win32 call.
        Err(InjectionError::Partial {
            sent: 0,
            expected: 1,
            win32: unsafe { GetLastError() },
        })
    } else {
        Ok(())
    }
}

pub fn is_foreground(target: TargetSnapshot) -> bool {
    if target.window_handle == 0 || target.process_id == 0 {
        return false;
    }
    if foreground_window_handle() != target.window_handle {
        return false;
    }
    let mut process_id = 0;
    let thread_id =
        unsafe { GetWindowThreadProcessId(target.window_handle as usize as HWND, &mut process_id) };
    process_id == target.process_id && (target.thread_id == 0 || thread_id == target.thread_id)
}

pub fn foreground_window_handle() -> u64 {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return 0;
    }
    let root = unsafe { GetAncestor(foreground, GA_ROOT) };
    let actual = if root.is_null() { foreground } else { root };
    actual as usize as u64
}

/// Windows drops what exceeds roughly 5,000 characters in one `SendInput`
/// call. A usual dictation stays far below and still arrives at once.
const TYPING_CHUNK_UNITS: usize = 2_000;

/// Submits one line as a single input sequence, or as a few long ones when it
/// exceeds what Windows takes at once. The complete sequence is built before
/// its final focus check and contains no Enter or clipboard shortcut.
pub fn type_text(
    target: TargetSnapshot,
    expected_focus: u64,
    text: &str,
    terminal_input: bool,
    verify_uia_focus: impl FnOnce() -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    let units = unicode_typing_units(text, terminal_input)?;
    ensure_injection_safe()?;
    let focused = check_paste_target_responsive(target, expected_focus)?;
    type_unicode_units(
        &units,
        || {
            verify_uia_focus()?;
            ensure_injection_safe()?;
            verify_paste_focus(target, focused)
        },
        || is_foreground(target),
        send,
    )
}

fn type_unicode_units(
    units: &[u16],
    check_focus: impl FnOnce() -> Result<(), InjectionError>,
    mut still_in_front: impl FnMut() -> bool,
    mut send_inputs: impl FnMut(&[INPUT]) -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    if units.is_empty() {
        return Ok(());
    }
    let chunks = typing_chunks(units, TYPING_CHUNK_UNITS)
        .map(|chunk| {
            chunk
                .iter()
                .flat_map(|unit| [unicode_key(*unit, false), unicode_key(*unit, true)])
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    check_focus()?;
    for inputs in &chunks {
        send_inputs(inputs)?;
        // Keys go to whatever is in front. If that changed, part of the text
        // may be missing, and the user must hear about it.
        if !still_in_front() {
            return Err(InjectionError::ForegroundLost);
        }
    }
    Ok(())
}

/// Never parts the two halves of one character.
fn typing_chunks(units: &[u16], limit: usize) -> impl Iterator<Item = &[u16]> {
    let mut rest = units;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = rest.len().min(limit);
        if end < rest.len() && (0xD800..0xDC00).contains(&rest[end - 1]) {
            end -= 1;
        }
        let (chunk, tail) = rest.split_at(end);
        rest = tail;
        Some(chunk)
    })
}

fn unicode_typing_units(text: &str, terminal_input: bool) -> Result<Vec<u16>, InjectionError> {
    if text.contains(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err(InjectionError::MultilineTyping);
    }
    if terminal_input && text.chars().any(char::is_control) {
        return Err(InjectionError::TerminalControlCharacters);
    }
    Ok(text.encode_utf16().collect())
}

fn unicode_key(unit: u16, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE | if key_up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: SYNTHETIC_MARKER,
            },
        },
    }
}

fn scan_code_key(layout: HKL, virtual_key: u16, key_up: bool) -> Result<INPUT, InjectionError> {
    marked_scan_code_key(layout, virtual_key, key_up, SYNTHETIC_MARKER)
}

fn marked_scan_code_key(
    layout: HKL,
    virtual_key: u16,
    key_up: bool,
    marker: usize,
) -> Result<INPUT, InjectionError> {
    // Scan codes preserve the physical metadata required by Raw Input, but the
    // mapping must be the current layout of the focus thread receiving them.
    let mapped = unsafe { MapVirtualKeyExW(u32::from(virtual_key), MAPVK_VK_TO_VSC_EX, layout) };
    if mapped == 0 {
        return Err(InjectionError::ShortcutUnavailable);
    }
    let extended = matches!(mapped & 0xff00, 0xe000 | 0xe100);
    Ok(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: (mapped & 0xff) as u16,
                dwFlags: KEYEVENTF_SCANCODE
                    | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 }
                    | if key_up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: marker,
            },
        },
    })
}

pub fn send_e2e_hotkey(trigger: u16) -> Result<(), InjectionError> {
    let layout = foreground_shortcut_layout(crate::target::capture_target())?;
    let inputs = [
        marked_scan_code_key(layout, VK_LCONTROL, false, E2E_HOTKEY_MARKER)?,
        marked_scan_code_key(layout, VK_LMENU, false, E2E_HOTKEY_MARKER)?,
        marked_scan_code_key(layout, trigger, false, E2E_HOTKEY_MARKER)?,
        marked_scan_code_key(layout, trigger, true, E2E_HOTKEY_MARKER)?,
        marked_scan_code_key(layout, VK_LMENU, true, E2E_HOTKEY_MARKER)?,
        marked_scan_code_key(layout, VK_LCONTROL, true, E2E_HOTKEY_MARKER)?,
    ];
    send(&inputs)
}

fn send_control_shortcut(
    layout: HKL,
    key: u16,
    with_shift: bool,
    dispatch: impl FnOnce(&[INPUT]) -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    ensure_injection_safe()?;
    let inputs = if with_shift {
        vec![
            scan_code_key(layout, VK_CONTROL, false)?,
            scan_code_key(layout, VK_SHIFT, false)?,
            scan_code_key(layout, key, false)?,
            scan_code_key(layout, key, true)?,
            scan_code_key(layout, VK_SHIFT, true)?,
            scan_code_key(layout, VK_CONTROL, true)?,
        ]
    } else {
        vec![
            scan_code_key(layout, VK_CONTROL, false)?,
            scan_code_key(layout, key, false)?,
            scan_code_key(layout, key, true)?,
            scan_code_key(layout, VK_CONTROL, true)?,
        ]
    };
    match dispatch(&inputs) {
        Ok(()) => Ok(()),
        Err(error @ InjectionError::Partial { sent, .. }) => {
            // Recover only events that belong to this exact synthetic batch.
            // Physical modifiers are never released by the application.
            if (1..inputs.len() as u32).contains(&sent) {
                let mut owned_key_ups = Vec::with_capacity(3);
                let key_down_at = if with_shift { 3 } else { 2 };
                let key_up_at = key_down_at + 1;
                if sent >= key_down_at && sent < key_up_at {
                    owned_key_ups.push(inputs[key_down_at as usize]);
                }
                if with_shift && (2..5).contains(&sent) {
                    owned_key_ups.push(inputs[4]);
                }
                owned_key_ups.push(inputs[inputs.len() - 1]);
                release_owned_keys_best_effort(&owned_key_ups);
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn send_shift_shortcut(
    layout: HKL,
    key: u16,
    dispatch: impl FnOnce(&[INPUT]) -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    ensure_injection_safe()?;
    let inputs = [
        scan_code_key(layout, VK_SHIFT, false)?,
        scan_code_key(layout, key, false)?,
        scan_code_key(layout, key, true)?,
        scan_code_key(layout, VK_SHIFT, true)?,
    ];
    match dispatch(&inputs) {
        Ok(()) => Ok(()),
        Err(error @ InjectionError::Partial { sent, .. }) => {
            if (1..inputs.len() as u32).contains(&sent) {
                let mut owned_key_ups = Vec::with_capacity(2);
                if (2..3).contains(&sent) {
                    owned_key_ups.push(inputs[2]);
                }
                owned_key_ups.push(inputs[3]);
                release_owned_keys_best_effort(&owned_key_ups);
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

fn release_owned_keys_best_effort(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    for _ in 0..3 {
        if send(inputs).is_ok() {
            break;
        }
        thread::yield_now();
    }
}

fn ensure_injection_safe() -> Result<(), InjectionError> {
    if crate::hotkeys::injection_is_safe() {
        Ok(())
    } else {
        Err(InjectionError::PhysicalModifiersHeld)
    }
}

fn send(inputs: &[INPUT]) -> Result<(), InjectionError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            mem::size_of::<INPUT>() as i32,
        )
    };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        Err(InjectionError::Partial {
            sent,
            expected: inputs.len() as u32,
            win32: unsafe { GetLastError() },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ES_PASSWORD, ES_READONLY, InjectionError, is_native_edit_class, native_edit_supported,
        send_prepared_paste, unicode_key, unicode_typing_units,
    };

    #[test]
    fn a_superseded_clipboard_blocks_the_prepared_paste() {
        let inputs = [unicode_key(b'v'.into(), false)];
        let result = send_prepared_paste(&inputs, || false, |_| panic!("no keys may be sent"));
        assert!(matches!(result, Err(InjectionError::ClipboardSuperseded)));
    }

    #[test]
    fn a_long_text_is_split_between_characters_and_nothing_is_lost() {
        let units = "😀".repeat(5).encode_utf16().collect::<Vec<_>>();
        let chunks = super::typing_chunks(&units, 3).collect::<Vec<_>>();
        assert!(chunks.iter().all(|chunk| String::from_utf16(chunk).is_ok()));
        assert_eq!(chunks.concat(), units);
        assert_eq!(super::typing_chunks(&units, 100).count(), 1);
    }

    #[test]
    fn typing_stops_and_reports_when_another_window_comes_to_the_front() {
        let units = vec![u16::from(b'a'); super::TYPING_CHUNK_UNITS * 2];
        let sent = std::cell::Cell::new(0);
        let result = super::type_unicode_units(
            &units,
            || Ok(()),
            || false,
            |inputs| {
                sent.set(sent.get() + inputs.len() / 2);
                Ok(())
            },
        );
        assert!(matches!(result, Err(InjectionError::ForegroundLost)));
        assert_eq!(sent.get(), super::TYPING_CHUNK_UNITS);
    }

    #[test]
    fn an_authorized_paste_preserves_the_partial_send_result() {
        let inputs = [
            unicode_key(b'v'.into(), false),
            unicode_key(b'v'.into(), true),
        ];
        let authorized = std::cell::Cell::new(false);
        let result = send_prepared_paste(
            &inputs,
            || {
                authorized.set(true);
                true
            },
            |prepared| {
                assert!(authorized.get());
                assert_eq!(prepared.len(), 2);
                Err(InjectionError::Partial {
                    sent: 1,
                    expected: 2,
                    win32: 0,
                })
            },
        );
        assert!(matches!(
            result,
            Err(InjectionError::Partial {
                sent: 1,
                expected: 2,
                win32: 0
            })
        ));
    }

    #[test]
    fn readonly_native_edit_does_not_fall_through_to_another_insertion_adapter() {
        assert!(matches!(
            native_edit_supported("RichEdit50W", ES_READONLY as isize),
            Err(InjectionError::ReadOnly)
        ));
    }

    #[test]
    fn typing_a_multiline_payload_is_rejected_before_any_key_can_be_sent() {
        for source in ["one\ntwo", "one\rtwo", "one\r\ntwo", "one\u{2028}two"] {
            assert!(matches!(
                unicode_typing_units(source, false),
                Err(InjectionError::MultilineTyping)
            ));
        }
        assert_eq!(
            unicode_typing_units("ok 🚀", false).unwrap(),
            "ok 🚀".encode_utf16().collect::<Vec<_>>()
        );
    }

    #[test]
    fn windows_terminal_unicode_typing_rejects_control_codes_before_dispatch() {
        for source in [
            "echo\u{3}hello",
            "echo\u{4}hello",
            "echo\thello",
            "echo\u{1b}",
            "echo\u{7f}",
            "echo\u{9b}",
        ] {
            assert!(
                matches!(
                    unicode_typing_units(source, true),
                    Err(InjectionError::TerminalControlCharacters)
                ),
                "{source:?}",
            );
        }
        assert!(unicode_typing_units("echo hello \u{4e16}\u{754c} \u{1f680}", true).is_ok());
        assert!(matches!(
            unicode_typing_units("echo\r\nhello", true),
            Err(InjectionError::MultilineTyping)
        ));
        assert!(unicode_typing_units("tab\tseparated", false).is_ok());
    }

    #[test]
    fn unicode_typing_dispatches_nothing_if_focus_changes() {
        let units = super::unicode_typing_units(&"a".repeat(687), false).unwrap();
        let result = super::type_unicode_units(
            &units,
            || Err(InjectionError::TargetChanged),
            || true,
            |_| panic!("a changed target must receive no events"),
        );
        assert!(matches!(result, Err(InjectionError::TargetChanged)));
    }

    #[test]
    fn long_unicode_input_including_a_surrogate_pair_uses_one_dispatch() {
        let mut batches = Vec::new();
        let units = super::unicode_typing_units(&format!("{}🙂", "a".repeat(687)), false).unwrap();
        super::type_unicode_units(
            &units,
            || Ok(()),
            || true,
            |inputs| {
                batches.push(inputs.len());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(batches, [units.len() * 2]);
    }

    #[test]
    fn a_native_password_is_a_terminal_denial_not_an_unsupported_adapter() {
        for class in ["Edit", "RICHEDIT50W", "WindowsForms10.EDIT.app"] {
            assert!(
                native_edit_supported(class, ES_PASSWORD as isize).is_err(),
                "{class}"
            );
        }
        assert!(matches!(native_edit_supported("Edit", 0), Ok(true)));
        assert!(matches!(
            native_edit_supported("Chrome_RenderWidgetHostHWND", 0),
            Ok(false)
        ));
    }

    #[test]
    fn a_dictation_is_found_at_the_positions_of_the_edit_field() {
        let find = |text: &str, wanted, line_break, caret| {
            super::last_occurrence(
                &text.encode_utf16().collect::<Vec<_>>(),
                wanted,
                line_break,
                caret,
            )
        };
        // The one that ends at the caret, or the only one.
        assert_eq!(find("да, нет, да", "да", "\r\n", 2), Some((0, 2)));
        assert_eq!(find("да, нет, да", "да", "\r\n", 11), Some((9, 11)));
        assert_eq!(find("да, нет, да \r\n", "да", "\r\n", 14), Some((9, 11)));
        assert_eq!(find("да, нет, да", "да", "\r\n", 5), None);
        assert_eq!(find("нет, да, нет", "да", "\r\n", 1), Some((5, 7)));
        // Never a part of another word.
        assert_eq!(find("когда", "да", "\r\n", 5), None);
        assert_eq!(find("дата", "да", "\r\n", 2), None);
        assert_eq!(find("когда да", "да", "\r\n", 0), Some((6, 8)));
        assert_eq!(find("😀 да", "да", "\r\n", 0), Some((3, 5)));
        // Line breaks take two positions in an Edit and one in a RichEdit.
        assert_eq!(find("a\r\nb\r\nc", "b\nc", "\r\n", 7), Some((3, 7)));
        assert_eq!(find("a\r\nb\r\nc", "b\nc", "\r", 5), Some((2, 5)));
        assert_eq!(find("другое", "да", "\r\n", 6), None);
    }

    #[test]
    fn recognizes_native_edit_control_classes() {
        assert!(is_native_edit_class("Edit"));
        assert!(is_native_edit_class("RichEditD2DPT"));
        assert!(is_native_edit_class("RICHEDIT50W"));
        assert!(is_native_edit_class(
            "WindowsForms10.EDIT.app.0.141b42a_r8_ad1"
        ));
        assert!(!is_native_edit_class("Chrome_RenderWidgetHostHWND"));
        assert!(!is_native_edit_class("CASCADIA_HOSTING_WINDOW_CLASS"));
    }
}
