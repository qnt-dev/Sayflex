use std::{ffi::c_void, mem, path::Path};

use rust_protocol::{ScreenPoint, TargetSnapshot};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::{
        Input::KeyboardAndMouse::GetKeyboardLayout,
        WindowsAndMessaging::{
            ES_PASSWORD, GA_ROOT, GUITHREADINFO, GWL_STYLE, GetAncestor, GetClassNameW,
            GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongPtrW,
            GetWindowThreadProcessId,
        },
    },
};

use crate::inject::{self, InjectionError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionCopyShortcut {
    ControlC,
    ControlShiftC,
    ControlInsert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteShortcut {
    ControlV,
    ControlShiftV,
    ShiftInsert,
}

pub fn capture_target() -> TargetSnapshot {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return TargetSnapshot::default();
    }
    let root = unsafe { GetAncestor(foreground, GA_ROOT) };
    let top_level = if root.is_null() { foreground } else { root };
    capture_window(top_level)
}

pub fn capture_window_handle(window_handle: u64) -> TargetSnapshot {
    capture_window(window_handle as usize as *mut c_void)
}

fn capture_window(top_level: *mut c_void) -> TargetSnapshot {
    let root = unsafe { GetAncestor(top_level, GA_ROOT) };
    let top_level = if root.is_null() { top_level } else { root };
    let mut process_id = 0_u32;
    let thread_id = unsafe { GetWindowThreadProcessId(top_level, &mut process_id) };
    let layout = unsafe { GetKeyboardLayout(thread_id) };
    TargetSnapshot {
        window_handle: top_level as usize as u64,
        process_id,
        thread_id,
        keyboard_layout: layout as usize as u64,
        focused_window_handle: native_focus_in_window(top_level, thread_id)
            .map(|window| window as usize as u64),
        uia_focus: None,
        selection_rect: None,
        pointer: captured_pointer(),
    }
}

pub fn capture_text_target() -> Option<TargetSnapshot> {
    capture_text_target_from(capture_target()).ok()
}

pub(crate) fn capture_text_target_from(
    target: TargetSnapshot,
) -> Result<TargetSnapshot, InjectionError> {
    checked_text_focus(target).map(|_| target)
}

pub(crate) fn checked_text_focus(
    target: TargetSnapshot,
) -> Result<Option<*mut c_void>, InjectionError> {
    if target.window_handle == 0 || target.process_id == 0 {
        return Err(InjectionError::TargetUnavailable);
    }
    if !inject::is_foreground(target) {
        return Err(InjectionError::TargetChanged);
    }
    let focus = native_focus_in_window(
        target.window_handle as usize as *mut c_void,
        target.thread_id,
    );
    let expected = target.focused_window_handle.unwrap_or_default();
    let actual = focus.map_or(0, |window| window as usize as u64);
    inject::verify_known_focus(expected, actual).inspect_err(|_| {
        crate::diagnostic_line(&format!(
            "target focus=native_child_mismatch pid={} window={} expected_child={expected} actual_child={actual}",
            target.process_id, target.window_handle
        ));
    })?;
    if focus.is_some_and(focused_control_is_password) {
        return Err(InjectionError::Protected);
    }
    if !inject::is_foreground(target) {
        return Err(InjectionError::TargetChanged);
    }
    Ok(focus)
}

fn native_focus_in_window(top_level: *mut c_void, thread_id: u32) -> Option<*mut c_void> {
    if top_level.is_null() || thread_id == 0 {
        return None;
    }
    let mut information = GUITHREADINFO {
        cbSize: mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let focus = (unsafe { GetGUIThreadInfo(thread_id, &mut information) } != 0)
        .then_some(information.hwndFocus)?;
    (!focus.is_null() && unsafe { GetAncestor(focus, GA_ROOT) } == top_level).then_some(focus)
}

fn focused_control_is_password(window: *mut c_void) -> bool {
    let mut class_name = [0_u16; 128];
    let copied = unsafe { GetClassNameW(window, class_name.as_mut_ptr(), class_name.len() as i32) };
    if copied <= 0 {
        return false;
    }
    let class_name = String::from_utf16_lossy(&class_name[..copied as usize]);
    inject::is_native_edit_class(&class_name)
        && (unsafe { GetWindowLongPtrW(window, GWL_STYLE) } & ES_PASSWORD as isize != 0)
}

pub fn selection_copy_shortcut(target: TargetSnapshot) -> Option<SelectionCopyShortcut> {
    process_name(target.process_id)
        .as_deref()
        .and_then(selection_copy_shortcut_for_process)
}

pub fn paste_shortcut(target: TargetSnapshot) -> PasteShortcut {
    process_name(target.process_id)
        .as_deref()
        .map(paste_shortcut_for_process)
        .unwrap_or(PasteShortcut::ControlV)
}

/// A window that hosts a command line. Keys sent there are commands, not
/// changes of a text field.
pub fn is_terminal_target(target: TargetSnapshot) -> bool {
    process_name(target.process_id)
        .as_deref()
        .is_some_and(is_terminal)
}

fn is_terminal(process_name: &str) -> bool {
    is_wezterm(process_name)
        || uses_control_shift_c(process_name)
        || uses_control_insert(process_name)
        || ["conhost", "cmd", "powershell", "pwsh"]
            .iter()
            .any(|candidate| process_name.eq_ignore_ascii_case(candidate))
}

pub fn is_wezterm_target(target: TargetSnapshot) -> bool {
    process_name(target.process_id)
        .as_deref()
        .is_some_and(is_wezterm)
}

pub(crate) fn is_browser_target(target: TargetSnapshot) -> bool {
    process_name(target.process_id).is_some_and(|name| {
        ["chrome", "msedge", "firefox", "brave", "opera", "vivaldi"]
            .iter()
            .any(|browser| name.eq_ignore_ascii_case(browser))
    })
}

fn selection_copy_shortcut_for_process(process_name: &str) -> Option<SelectionCopyShortcut> {
    if is_wezterm(process_name) || uses_control_insert(process_name) {
        Some(SelectionCopyShortcut::ControlInsert)
    } else if uses_control_shift_c(process_name) {
        Some(SelectionCopyShortcut::ControlShiftC)
    } else if [
        "notepad", "wordpad", "winword", "excel", "powerpnt", "chrome", "msedge", "firefox",
        "brave", "opera", "vivaldi", "telegram",
    ]
    .iter()
    .any(|candidate| process_name.eq_ignore_ascii_case(candidate))
    {
        Some(SelectionCopyShortcut::ControlC)
    } else {
        // An unknown window can be a console host or an editor with an
        // integrated terminal. UIA and WM_COPY remain available to it.
        None
    }
}

fn paste_shortcut_for_process(process_name: &str) -> PasteShortcut {
    if is_wezterm(process_name) || uses_control_shift_c(process_name) {
        PasteShortcut::ControlShiftV
    } else if uses_control_insert(process_name) {
        PasteShortcut::ShiftInsert
    } else {
        PasteShortcut::ControlV
    }
}

fn is_wezterm(process_name: &str) -> bool {
    process_name.eq_ignore_ascii_case("wezterm-gui")
}

fn uses_control_shift_c(process_name: &str) -> bool {
    [
        "WindowsTerminal",
        "OpenConsole",
        "alacritty",
        "kitty",
        "tabby",
        "Hyper",
    ]
    .iter()
    .any(|candidate| process_name.eq_ignore_ascii_case(candidate))
}

fn uses_control_insert(process_name: &str) -> bool {
    ["mintty", "putty", "puttytel"]
        .iter()
        .any(|candidate| process_name.eq_ignore_ascii_case(candidate))
}

fn process_name(process_id: u32) -> Option<String> {
    process_path(process_id)?
        .file_stem()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
}

pub fn process_path(process_id: u32) -> Option<std::path::PathBuf> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        return None;
    }
    let mut buffer = vec![0_u16; 32_768];
    let mut length = buffer.len() as u32;
    let success =
        unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length) } != 0;
    unsafe {
        let _ = CloseHandle(process);
    }
    if !success {
        return None;
    }
    let full_path = String::from_utf16(&buffer[..length as usize]).ok()?;
    Some(Path::new(&full_path).to_path_buf())
}

/// Names the window that is in front right now, for a diagnostic line: its
/// process, executable and window class. Never the title, which can carry a
/// document name, a chat partner or a page the user is reading.
pub fn describe_foreground() -> String {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return "foreground_pid=0 foreground_exe=none foreground_class=none".to_owned();
    }
    let root = unsafe { GetAncestor(foreground, GA_ROOT) };
    let top_level = if root.is_null() { foreground } else { root };
    let mut process_id = 0_u32;
    unsafe {
        GetWindowThreadProcessId(top_level, &mut process_id);
    }
    let mut class_name = [0_u16; 128];
    let copied =
        unsafe { GetClassNameW(top_level, class_name.as_mut_ptr(), class_name.len() as i32) };
    let class_name = if copied > 0 {
        String::from_utf16_lossy(&class_name[..copied as usize])
    } else {
        "unknown".to_owned()
    };
    format!(
        "foreground_pid={process_id} foreground_hwnd={} foreground_exe={} foreground_class={}",
        top_level as usize as u64,
        process_name(process_id).unwrap_or_else(|| "unknown".to_owned()),
        class_name.replace(' ', "_"),
    )
}

pub fn capture_focused_target() -> TargetSnapshot {
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_null() {
        return TargetSnapshot::default();
    }
    let mut process_id = 0_u32;
    let mut thread_id = unsafe { GetWindowThreadProcessId(foreground, &mut process_id) };
    let mut information = GUITHREADINFO {
        cbSize: mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let focused = if unsafe { GetGUIThreadInfo(thread_id, &mut information) } != 0
        && !information.hwndFocus.is_null()
    {
        information.hwndFocus
    } else {
        foreground
    };
    thread_id = unsafe { GetWindowThreadProcessId(focused, &mut process_id) };
    let layout = unsafe { GetKeyboardLayout(thread_id) };
    TargetSnapshot {
        window_handle: focused as usize as u64,
        process_id,
        thread_id,
        keyboard_layout: layout as usize as u64,
        focused_window_handle: None,
        uia_focus: None,
        selection_rect: None,
        pointer: captured_pointer(),
    }
}

fn captured_pointer() -> Option<ScreenPoint> {
    let mut point = windows_sys::Win32::Foundation::POINT::default();
    (unsafe { GetCursorPos(&mut point) } != 0).then_some(ScreenPoint {
        x: point.x,
        y: point.y,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        PasteShortcut, SelectionCopyShortcut, is_wezterm, paste_shortcut_for_process,
        selection_copy_shortcut_for_process,
    };

    #[test]
    fn wezterm_never_uses_interrupt_as_its_copy_shortcut() {
        assert_eq!(
            selection_copy_shortcut_for_process("wezterm-gui"),
            Some(SelectionCopyShortcut::ControlInsert)
        );
        assert_eq!(
            selection_copy_shortcut_for_process("WEZTERM-GUI"),
            Some(SelectionCopyShortcut::ControlInsert)
        );
        assert_eq!(
            paste_shortcut_for_process("wezterm-gui"),
            PasteShortcut::ControlShiftV
        );
    }

    #[test]
    fn normal_editors_keep_standard_copy_behavior() {
        assert_eq!(
            selection_copy_shortcut_for_process("notepad"),
            Some(SelectionCopyShortcut::ControlC)
        );
        assert_eq!(
            paste_shortcut_for_process("notepad"),
            PasteShortcut::ControlV
        );
        assert!(!is_wezterm("notepad"));
    }

    #[test]
    fn telegram_desktop_uses_standard_copy_when_accessibility_has_no_selection() {
        assert_eq!(
            selection_copy_shortcut_for_process("Telegram"),
            Some(SelectionCopyShortcut::ControlC)
        );
    }

    #[test]
    fn modern_terminal_hosts_use_their_non_interrupting_copy_shortcut() {
        for process in [
            "WindowsTerminal",
            "OpenConsole",
            "alacritty",
            "kitty",
            "tabby",
            "Hyper",
        ] {
            assert_eq!(
                selection_copy_shortcut_for_process(process),
                Some(SelectionCopyShortcut::ControlShiftC),
                "{process}"
            );
            assert_eq!(
                paste_shortcut_for_process(process),
                PasteShortcut::ControlShiftV,
                "{process}"
            );
        }
    }

    #[test]
    fn unknown_and_integrated_console_hosts_never_receive_an_injected_copy_chord() {
        for process in [
            "conhost",
            "cmd",
            "powershell",
            "pwsh",
            "python",
            "Code",
            "idea64",
            "unknown",
        ] {
            assert_eq!(
                selection_copy_shortcut_for_process(process),
                None,
                "{process}"
            );
        }
    }

    #[test]
    fn classic_terminal_hosts_use_control_insert() {
        for process in ["mintty", "putty", "puttytel"] {
            assert_eq!(
                selection_copy_shortcut_for_process(process),
                Some(SelectionCopyShortcut::ControlInsert),
                "{process}"
            );
            assert_eq!(
                paste_shortcut_for_process(process),
                PasteShortcut::ShiftInsert,
                "{process}"
            );
        }
    }
}
