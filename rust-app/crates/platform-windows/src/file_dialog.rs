use std::{
    cell::Cell,
    ffi::{OsString, c_void},
    io,
    os::windows::ffi::OsStringExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    ptr,
    sync::{Mutex, PoisonError},
    thread,
};

use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM},
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            Threading::GetCurrentThreadId,
        },
        UI::{
            Controls::Dialogs::{
                CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST,
                OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
                OPENFILENAMEW,
            },
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                EnumThreadWindows, IDNO, IsWindow, IsWindowVisible, KillTimer, PostMessageW,
                SetTimer, WM_CLOSE, WM_COMMAND,
            },
        },
    },
    core::BOOL,
};

const MAX_PATH_CHARS: usize = 32_768;
const OWNER_CHECK_MILLIS: u32 = 250;

/// Owners with an open dialog. Windows disables an owner only while its dialog
/// is visible, so a fast second request must be refused here.
static OPEN_DIALOGS: Mutex<Vec<Option<u64>>> = Mutex::new(Vec::new());

thread_local! {
    static WATCHED_OWNER: Cell<HWND> = const { Cell::new(ptr::null_mut()) };
}

/// Asks where to save a file. `kind` is its name for people and its extension.
///
/// The dialog has its own thread, so the calling UI thread keeps handling its
/// events. `on_choice` receives the result on that thread, exactly once;
/// `Ok(None)` means that the user cancelled or that the owner window closed or
/// was hidden.
///
/// While a dialog of the same owner is open, a second request returns
/// [`io::ErrorKind::ResourceBusy`] and never calls its `on_choice`.
pub fn save_file_dialog(
    owner_window_handle: Option<u64>,
    suggested_name: &str,
    kind: (&str, &str),
    on_choice: impl FnOnce(io::Result<Option<PathBuf>>) + Send + 'static,
) -> io::Result<()> {
    let (name, extension) = kind;
    let pattern = format!("*.{extension}");
    let dialog = FileDialog {
        saves: true,
        name: file_name(suggested_name),
        title: Vec::new(),
        filter: filter(&[(name, &pattern)]),
        extension: wide(extension),
    };
    show(owner_window_handle, dialog, on_choice)
}

/// Asks for an existing file. Each kind is a name for people and its patterns,
/// separated by semicolons. The rest is as in [`save_file_dialog`].
pub fn open_file_dialog(
    owner_window_handle: Option<u64>,
    title: &str,
    kinds: &[(&str, &str)],
    on_choice: impl FnOnce(io::Result<Option<PathBuf>>) + Send + 'static,
) -> io::Result<()> {
    let dialog = FileDialog {
        saves: false,
        name: Vec::new(),
        title: wide(title),
        filter: filter(kinds),
        extension: Vec::new(),
    };
    show(owner_window_handle, dialog, on_choice)
}

fn show(
    owner: Option<u64>,
    dialog: FileDialog,
    on_choice: impl FnOnce(io::Result<Option<PathBuf>>) + Send + 'static,
) -> io::Result<()> {
    run_on_dialog_thread(
        owner,
        move || {
            let _com = ComApartment::enter();
            let _watch = OwnerWatch::start(owner);
            dialog.run(owner)
        },
        on_choice,
    )
}

fn run_on_dialog_thread(
    owner: Option<u64>,
    show: impl FnOnce() -> io::Result<Option<PathBuf>> + Send + 'static,
    on_choice: impl FnOnce(io::Result<Option<PathBuf>>) + Send + 'static,
) -> io::Result<()> {
    let open = OpenDialog::claim(owner).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::ResourceBusy,
            "a save dialog of this window is already open",
        )
    })?;
    thread::Builder::new()
        .name("file-dialog".to_owned())
        .spawn(move || {
            let choice = catch_unwind(AssertUnwindSafe(show))
                .unwrap_or_else(|_| Err(io::Error::other("the file dialog thread panicked")));
            // The receiver of the choice may open the next dialog at once.
            drop(open);
            on_choice(choice);
        })
        .map(drop)
}

struct OpenDialog(Option<u64>);

impl OpenDialog {
    fn claim(owner: Option<u64>) -> Option<Self> {
        let mut open = OPEN_DIALOGS.lock().unwrap_or_else(PoisonError::into_inner);
        if open.contains(&owner) {
            return None;
        }
        open.push(owner);
        Some(Self(owner))
    }
}

impl Drop for OpenDialog {
    fn drop(&mut self) {
        OPEN_DIALOGS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|owner| *owner != self.0);
    }
}

/// The shell parts of the dialog need a single-threaded COM apartment.
struct ComApartment(bool);

impl ComApartment {
    fn enter() -> Self {
        // SAFETY: a successful call, S_FALSE included, is balanced in Drop on
        // the same thread.
        Self(
            unsafe {
                CoInitializeEx(
                    ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            } >= 0,
        )
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful initialization of this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// The owner lives on another thread, so its end does not reliably close the
/// dialog. The dialog's own message loop runs this timer.
struct OwnerWatch(usize);

impl OwnerWatch {
    fn start(owner: Option<u64>) -> Self {
        let Some(owner) = owner else {
            return Self(0);
        };
        WATCHED_OWNER.set(owner as usize as HWND);
        // SAFETY: a null window makes this a timer of the current thread.
        Self(unsafe {
            SetTimer(
                ptr::null_mut(),
                0,
                OWNER_CHECK_MILLIS,
                Some(close_dialog_without_owner),
            )
        })
    }
}

impl Drop for OwnerWatch {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: the timer belongs to this thread and was created above.
            unsafe { KillTimer(ptr::null_mut(), self.0) };
        }
    }
}

unsafe extern "system" fn close_dialog_without_owner(_: HWND, _: u32, _: usize, _: u32) {
    let owner = WATCHED_OWNER.get();
    // SAFETY: both calls accept a handle whose window no longer exists.
    if unsafe { IsWindow(owner) != 0 && IsWindowVisible(owner) != 0 } {
        return;
    }
    // SAFETY: the callback only posts messages to windows of this thread.
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(cancel_window), 0);
    }
}

/// Closes the innermost dialog: a question on top of it disables the others.
unsafe extern "system" fn cancel_window(window: HWND, _: LPARAM) -> BOOL {
    // SAFETY: the window was just enumerated and belongs to this thread.
    unsafe {
        if IsWindowVisible(window) != 0 && IsWindowEnabled(window) != 0 {
            // The question about an existing file has no cancel button and
            // ignores a close. "No" leads back to the dialog below it.
            PostMessageW(window, WM_COMMAND, IDNO as usize, 0);
            PostMessageW(window, WM_CLOSE, 0, 0);
        }
    }
    1
}

fn wide(text: &str) -> Vec<u16> {
    text.replace('\0', " ").encode_utf16().chain([0]).collect()
}

/// Name and pattern pairs. Windows ends the list at an empty string.
fn filter(kinds: &[(&str, &str)]) -> Vec<u16> {
    kinds
        .iter()
        .flat_map(|(name, patterns)| wide(name).into_iter().chain(wide(patterns)))
        .chain([0])
        .collect()
}

/// A suggested name that Windows accepts.
fn file_name(suggested: &str) -> Vec<u16> {
    suggested
        .replace(
            |character: char| character.is_control() || r#"\/:*?"<>|"#.contains(character),
            "_",
        )
        .encode_utf16()
        .collect()
}

/// All strings end with a zero, except `name`. Empty ones are not passed on.
struct FileDialog {
    saves: bool,
    name: Vec<u16>,
    title: Vec<u16>,
    filter: Vec<u16>,
    extension: Vec<u16>,
}

impl FileDialog {
    fn run(&self, owner: Option<u64>) -> io::Result<Option<PathBuf>> {
        let mut file = vec![0_u16; MAX_PATH_CHARS];
        let length = self.name.len().min(file.len() - 1);
        file[..length].copy_from_slice(&self.name[..length]);
        let pointer = |text: &[u16]| {
            if text.len() <= 1 {
                ptr::null()
            } else {
                text.as_ptr()
            }
        };
        let mut dialog = OPENFILENAMEW {
            lStructSize: u32::try_from(std::mem::size_of::<OPENFILENAMEW>())
                .expect("OPENFILENAMEW size fits in u32"),
            hwndOwner: owner.map_or(ptr::null_mut(), |handle| handle as usize as *mut c_void),
            lpstrFilter: pointer(&self.filter),
            nFilterIndex: 1,
            lpstrFile: file.as_mut_ptr(),
            nMaxFile: u32::try_from(file.len()).expect("dialog buffer length fits in u32"),
            lpstrTitle: pointer(&self.title),
            Flags: OFN_NOCHANGEDIR
                | OFN_PATHMUSTEXIST
                | OFN_HIDEREADONLY
                | if self.saves {
                    OFN_OVERWRITEPROMPT
                } else {
                    OFN_FILEMUSTEXIST
                },
            lpstrDefExt: pointer(&self.extension),
            ..Default::default()
        };

        // SAFETY: every pointer in `dialog` refers to a live, writable or
        // immutable UTF-16 buffer for the duration of the modal call. The owner
        // handle is a window identity obtained from the live Slint surface.
        let chosen = unsafe {
            if self.saves {
                GetSaveFileNameW(&mut dialog)
            } else {
                GetOpenFileNameW(&mut dialog)
            }
        };
        if chosen == 0 {
            // SAFETY: this reads thread-local common-dialog status immediately
            // after the failed call. Zero means that the user cancelled.
            let error = unsafe { CommDlgExtendedError() };
            return if error == 0 {
                Ok(None)
            } else {
                Err(io::Error::other(format!(
                    "Windows file dialog failed with code {error}"
                )))
            };
        }

        let length = file
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(file.len());
        // Windows allows names that are not valid Unicode.
        Ok(Some(PathBuf::from(OsString::from_wide(&file[..length]))))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        path::PathBuf,
        ptr,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GW_ENABLEDPOPUP, GetWindow, MSG,
            PM_REMOVE, PeekMessageW, WS_POPUP, WS_VISIBLE,
        },
    };

    use super::{file_name, filter, run_on_dialog_thread, save_file_dialog};

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    fn a_second_dialog_waits_until_the_first_one_of_its_window_is_closed() {
        const OWNER: Option<u64> = Some(0x5afe_0001);
        let (close, closed) = mpsc::channel::<()>();
        let (chosen, choice) = mpsc::channel();
        let first = chosen.clone();
        run_on_dialog_thread(
            OWNER,
            move || {
                closed.recv().unwrap();
                Ok(Some(PathBuf::from("first.png")))
            },
            move |result| {
                first
                    .send((thread::current().id(), result.unwrap()))
                    .unwrap()
            },
        )
        .unwrap();

        let refused = run_on_dialog_thread(
            OWNER,
            || panic!("a second dialog must not open"),
            |_| panic!("a refused dialog has no choice"),
        );
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::ResourceBusy);

        // Another result window is independent.
        let other = chosen.clone();
        run_on_dialog_thread(
            Some(0x5afe_0002),
            || Ok(None),
            move |result| {
                other
                    .send((thread::current().id(), result.unwrap()))
                    .unwrap()
            },
        )
        .unwrap();
        assert_eq!(choice.recv_timeout(WAIT).unwrap().1, None);

        close.send(()).unwrap();
        let (dialog_thread, path) = choice.recv_timeout(WAIT).unwrap();
        assert_eq!(path, Some(PathBuf::from("first.png")));
        assert_ne!(dialog_thread, thread::current().id());

        // The window is free again before its choice is reported.
        run_on_dialog_thread(
            OWNER,
            || Ok(None),
            move |result| {
                chosen
                    .send((thread::current().id(), result.unwrap()))
                    .unwrap()
            },
        )
        .unwrap();
        assert_eq!(choice.recv_timeout(WAIT).unwrap().1, None);
    }

    #[test]
    fn windows_gets_a_clean_name_and_a_finished_list_of_kinds() {
        assert_eq!(
            String::from_utf16_lossy(&file_name("Plan: 1/2 <final>?.srt")),
            "Plan_ 1_2 _final__.srt"
        );
        assert_eq!(
            String::from_utf16_lossy(&filter(&[("Audio", "*.mp3;*.wav"), ("All\0files", "*.*")])),
            "Audio\0*.mp3;*.wav\0All files\0*.*\0\0"
        );
    }

    #[test]
    fn a_failed_dialog_still_reports_and_frees_its_window() {
        const OWNER: Option<u64> = Some(0x5afe_0003);
        for _ in 0..2 {
            let (chosen, choice) = mpsc::channel();
            run_on_dialog_thread(
                OWNER,
                || panic!("expected test panic"),
                move |result| chosen.send(result.is_err()).unwrap(),
            )
            .unwrap();
            assert!(choice.recv_timeout(WAIT).unwrap());
        }
    }

    #[test]
    #[ignore = "opt-in; shows the real save dialog for about a second"]
    fn closing_the_owner_closes_the_real_dialog() {
        fn pump() {
            let mut message = MSG::default();
            // SAFETY: the storage is writable and this thread owns the queue.
            unsafe {
                while PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
        // SAFETY: the system class exists and the strings outlive the call.
        let owner: HWND = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                40,
                40,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!owner.is_null());
        let (chosen, choice) = mpsc::channel();
        save_file_dialog(
            Some(owner as usize as u64),
            "probe.png",
            ("PNG", "png"),
            move |result| chosen.send(result.unwrap()).unwrap(),
        )
        .unwrap();

        // This thread keeps running while the dialog is open.
        let deadline = Instant::now() + WAIT;
        // SAFETY: the owner is alive until it is destroyed below.
        while unsafe { GetWindow(owner, GW_ENABLEDPOPUP) }.is_null() {
            assert!(Instant::now() < deadline, "the dialog did not appear");
            assert!(choice.try_recv().is_err(), "the dialog closed by itself");
            pump();
        }
        // SAFETY: the window was created by this thread.
        unsafe { DestroyWindow(owner) };
        let deadline = Instant::now() + WAIT;
        let closed = loop {
            pump();
            if let Ok(choice) = choice.try_recv() {
                break choice;
            }
            assert!(Instant::now() < deadline, "the dialog outlived its owner");
        };
        assert_eq!(closed, None);
    }
}
