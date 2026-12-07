use std::{mem, thread};

use rust_protocol::TargetSnapshot;
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{GetLastError, HWND},
    UI::{
        Input::KeyboardAndMouse::{
            HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX,
            MapVirtualKeyExW, SendInput, VK_C, VK_CONTROL, VK_INSERT, VK_LCONTROL, VK_LMENU,
            VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{
            ES_PASSWORD, ES_READONLY, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW,
            GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, SMTO_ABORTIFHUNG,
            SMTO_BLOCK, SMTO_ERRORONEXIT, SendMessageTimeoutW, WM_COPY, WM_NULL,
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
    #[error("typing stopped after {units_sent} of {total_units} UTF-16 units: {cause}")]
    TypingInterrupted {
        units_sent: u32,
        total_units: u32,
        #[source]
        cause: Box<InjectionError>,
    },
}

const EM_REPLACESEL: u32 = 0x00c2;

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
    let window = if focused == 0 {
        target.window_handle
    } else {
        focused
    };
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
    if responded == 0 {
        return Err(InjectionError::TargetUnavailable);
    }
    verify_paste_focus(target, focused)?;
    Ok(focused)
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

/// Characters typed per `SendInput` call. The target window is checked
/// between batches, so a switch to another window stops the typing.
const TYPED_BATCH: usize = 24;

/// Types one line as Unicode keystrokes without activating the target's Enter
/// shortcut. Multi-line text remains available to copy or insert through an
/// adapter that supports replacing a native text selection.
pub fn type_text(
    target: TargetSnapshot,
    expected_focus: u64,
    text: &str,
    terminal_input: bool,
    mut verify_uia_focus: impl FnMut() -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    let units = unicode_typing_units(text, terminal_input)?;
    ensure_injection_safe()?;
    let focused = ensure_target_not_protected(target)?;
    verify_known_focus(expected_focus, focused)?;
    type_unicode_units(
        &units,
        || {
            verify_uia_focus()?;
            ensure_injection_safe()?;
            verify_paste_focus(target, focused)
        },
        send,
    )
}

fn type_unicode_units(
    mut units: &[u16],
    mut check_focus: impl FnMut() -> Result<(), InjectionError>,
    mut send_batch: impl FnMut(&[INPUT]) -> Result<(), InjectionError>,
) -> Result<(), InjectionError> {
    let expected = units.len() as u32;
    let mut typed = 0;
    while !units.is_empty() {
        let mut batch_len = units.len().min(TYPED_BATCH);
        // Keep both units of a supplementary character in the same dispatch.
        if batch_len < units.len() && (0xd800..=0xdbff).contains(&units[batch_len - 1]) {
            batch_len -= 1;
        }
        let (batch, remaining) = units.split_at(batch_len);
        let dispatch = check_focus().and_then(|()| {
            let inputs = batch
                .iter()
                .flat_map(|unit| [unicode_key(*unit, false), unicode_key(*unit, true)])
                .collect::<Vec<_>>();
            send_batch(&inputs)
        });
        if let Err(error) = dispatch {
            return Err(if typed == 0 {
                error
            } else {
                InjectionError::TypingInterrupted {
                    units_sent: typed,
                    total_units: expected,
                    cause: Box::new(error),
                }
            });
        }
        typed += batch.len() as u32;
        units = remaining;
    }
    Ok(())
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
    fn unicode_typing_rechecks_focus_between_batches() {
        use std::cell::Cell;

        let checks = Cell::new(0);
        let mut batches = Vec::new();
        let units =
            super::unicode_typing_units(&"a".repeat(super::TYPED_BATCH + 1), false).unwrap();
        let result = super::type_unicode_units(
            &units,
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    Ok(())
                } else {
                    Err(InjectionError::TargetChanged)
                }
            },
            |inputs| {
                batches.push(inputs.len());
                Ok(())
            },
        );

        assert_eq!(checks.get(), 2);
        assert_eq!(batches, [super::TYPED_BATCH * 2]);
        assert!(matches!(
            result,
            Err(InjectionError::TypingInterrupted { units_sent, total_units, cause })
                if units_sent == super::TYPED_BATCH as u32
                    && total_units == units.len() as u32
                    && matches!(*cause, InjectionError::TargetChanged)
        ));
    }

    #[test]
    fn unicode_typing_keeps_a_surrogate_pair_in_one_batch() {
        let mut batches = Vec::new();
        let units = super::unicode_typing_units(
            &format!("{}🙂", "a".repeat(super::TYPED_BATCH - 1)),
            false,
        )
        .unwrap();
        super::type_unicode_units(
            &units,
            || Ok(()),
            |inputs| {
                batches.push(inputs.len());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(batches, [(super::TYPED_BATCH - 1) * 2, 4]);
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
