use std::{
    cell::RefCell,
    ffi::c_void,
    mem, ptr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rust_protocol::TargetSnapshot;
use thiserror::Error;
use windows_sys::Win32::{
    Foundation::{
        ERROR_SUCCESS, GetLastError, GlobalFree, HANDLE, HWND, LPARAM, LRESULT, SetLastError,
        WPARAM,
    },
    Globalization::{GetACP, MultiByteToWideChar, WideCharToMultiByte},
    System::{
        Com::{STGMEDIUM, STGMEDIUM_0, TYMED_ENHMF, TYMED_GDI, TYMED_HGLOBAL, TYMED_MFPICT},
        DataExchange::{
            CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
            GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
            GetOpenClipboardWindow, IsClipboardFormatAvailable, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{
            CF_BITMAP, CF_ENHMETAFILE, CF_METAFILEPICT, CF_PALETTE, CF_TEXT, CF_UNICODETEXT,
            OleDuplicateData, OleInitialize, OleUninitialize, ReleaseStgMedium,
        },
    },
    UI::WindowsAndMessaging::{
        CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GA_ROOT,
        GWLP_USERDATA, GetAncestor, GetWindowLongPtrW, GetWindowThreadProcessId, HWND_MESSAGE,
        KillTimer, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SetTimer, SetWindowLongPtrW,
        TranslateMessage, WM_NCCREATE, WM_RENDERFORMAT, WM_TIMER, WNDCLASSW,
    },
};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ClipboardError {
    #[error("clipboard is busy")]
    Busy,
    #[error("clipboard allocation failed")]
    Allocation,
    #[error("clipboard does not contain Unicode text")]
    NoText,
    #[error("selected text was not copied before the timeout")]
    CopyTimeout,
    #[error("clipboard data is invalid")]
    InvalidData,
    #[error("the target application changed before paste")]
    TargetChanged,
    #[error("insertion into a password or protected field is blocked")]
    Protected,
    #[error("paste shortcut injection failed")]
    Paste,
    #[error("paste was dispatched but delivery is unconfirmed; do not retry automatically")]
    DeliveryUnconfirmed,
    #[error("the clipboard was superseded before the target requested the insertion payload")]
    Superseded,
    #[error("OLE clipboard operation failed with HRESULT {0:#010x}")]
    Ole(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardCaptureMethod {
    WindowMessage,
    Shortcut,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClipboardCapture {
    pub text: String,
    pub method: ClipboardCaptureMethod,
}

pub struct ClipboardApartment {
    initialized: bool,
}

/// A capture or explicit copy owns only fully materialized data. Its private
/// message-only window also distinguishes capture restoration from a new Copy.
struct ClipboardCaptureOwner {
    hwnd: HWND,
}

impl ClipboardCaptureOwner {
    fn create() -> Result<Self, ClipboardError> {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(ClipboardError::Allocation);
        }
        Ok(Self { hwnd })
    }

    fn settled_sequence(&self) -> Result<u32, ClipboardError> {
        self.settled_sequence_with_attempts(CLIPBOARD_OPEN_ATTEMPTS)
    }

    fn settled_sequence_with_attempts(&self, attempts: usize) -> Result<u32, ClipboardError> {
        // Closing a write can synthesize additional text formats. Reopen to
        // observe the settled token, but only while this exact window still
        // owns the clipboard; a foreign or anonymous publisher is never ours.
        with_open_clipboard_attempts(self.hwnd, attempts, || {
            settled_capture_sequence(
                self.hwnd as usize as u64,
                unsafe { GetClipboardOwner() } as usize as u64,
                unsafe { GetClipboardSequenceNumber() },
            )
        })
    }
}

impl Drop for ClipboardCaptureOwner {
    fn drop(&mut self) {
        // Every format was provided with a real data handle. Destroying this
        // owner does not require rendering or replacing the restored clipboard.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

const PASTE_READ_ACK_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Some programs read the clipboard more than once for one paste. The payload
/// stays this long after the last read before the previous contents return.
const PASTE_READ_SETTLE: Duration = Duration::from_millis(300);
static CLIPBOARD_TRANSACTION: Mutex<()> = Mutex::new(());

pub(crate) fn begin_clipboard_transaction() -> Result<MutexGuard<'static, ()>, ClipboardError> {
    // Never wait on the insertion STA: it must keep servicing COM/window
    // messages, including delayed clipboard rendering for other processes.
    CLIPBOARD_TRANSACTION
        .try_lock()
        .map_err(|_| ClipboardError::Busy)
}
// Clipboard brokers and synchronizers can materialize delayed data before an
// Electron/Chromium editor consumes the paste command. Keep the transaction
// alive long enough for that editor to read the already-materialized payload;
// restoring immediately after an anonymous read races the actual target.
const PASTE_READ_POLL_INTERVAL: Duration = Duration::from_millis(2);
const RESTORE_RETRY_TIMER: usize = 1;
const RESTORE_RETRY_PERIOD_MS: u32 = 250;
const RESTORE_IDLE_ATTEMPTS: u8 = 8;
const CLIPBOARD_OPEN_ATTEMPTS: usize = 12;
const CAPTURE_RESTORE_RETRIES: usize = 2;
const CAPTURE_RESTORE_OPEN_ATTEMPTS: usize = 2;
const RENDER_WINDOW_CLASS: &[u16] = &[
    b'S' as u16,
    b'a' as u16,
    b'y' as u16,
    b'F' as u16,
    b'l' as u16,
    b'e' as u16,
    b'x' as u16,
    b'.' as u16,
    b'C' as u16,
    b'l' as u16,
    b'i' as u16,
    b'p' as u16,
    b'b' as u16,
    b'o' as u16,
    b'a' as u16,
    b'r' as u16,
    b'd' as u16,
    b'T' as u16,
    b'r' as u16,
    b'a' as u16,
    b'n' as u16,
    b's' as u16,
    b'a' as u16,
    b'c' as u16,
    b't' as u16,
    b'i' as u16,
    b'o' as u16,
    b'n' as u16,
    0,
];

#[derive(Default)]
struct ClipboardRenderState {
    payload: String,
    target: TargetSnapshot,
    paste_focus: u64,
    generation: u64,
    accepts_render_requests: bool,
    rendered: bool,
    target_requested: bool,
    render_failed: bool,
    foreign_render_logged: bool,
    /// ANSI text renders requested by consumers. Windows would otherwise
    /// synthesize CF_TEXT silently; offering it ourselves makes every such
    /// request visible in the diagnostic log.
    ansi_renders: u32,
    last_render: Option<Instant>,
    target_process_requested: bool,
    pending_restore: Option<PendingRestore>,
}

struct PendingRestore {
    snapshot: ClipboardSnapshot,
    publication: ClipboardPublication,
    cleared_temporary_payload: bool,
    remaining_idle_attempts: u8,
}

impl ClipboardRenderState {
    /// Some consumer has materialized the payload, as Unicode or as ANSI text.
    fn any_rendered(&self) -> bool {
        self.rendered || self.ansi_renders > 0
    }

    fn retire_payload(&mut self) {
        self.accepts_render_requests = false;
        self.payload.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClipboardPublication {
    generation: u64,
    replacement_sequence: u32,
}

/// Long-lived delayed-rendering owner for automatic insertion. The payload is
/// not materialized until a consumer asks for CF_UNICODETEXT, which lets the
/// insertion worker distinguish a target read from mere SendInput acceptance.
pub struct ClipboardPasteHost {
    hwnd: HWND,
    state: Box<RefCell<ClipboardRenderState>>,
    shutting_down: Arc<AtomicBool>,
}

impl ClipboardPasteHost {
    pub(crate) fn create(shutting_down: Arc<AtomicBool>) -> Result<Self, ClipboardError> {
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        if instance.is_null() {
            return Err(ClipboardError::Allocation);
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(clipboard_render_window_proc),
            hInstance: instance,
            lpszClassName: RENDER_WINDOW_CLASS.as_ptr(),
            ..Default::default()
        };
        unsafe {
            // RegisterClassW can legitimately report an existing class when a
            // smoke fixture starts a second host in the same process. Window
            // creation below remains the authoritative success check.
            let _ = RegisterClassW(&raw const class);
        }

        let mut state = Box::<RefCell<ClipboardRenderState>>::default();
        let state_pointer = (&mut *state as *mut RefCell<ClipboardRenderState>).cast::<c_void>();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                RENDER_WINDOW_CLASS.as_ptr(),
                RENDER_WINDOW_CLASS.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                instance,
                state_pointer,
            )
        };
        if hwnd.is_null() {
            return Err(ClipboardError::Allocation);
        }
        Ok(Self {
            hwnd,
            state,
            shutting_down,
        })
    }

    fn publish_if_unchanged(
        &mut self,
        expected_sequence: u32,
        payload: &str,
        target: TargetSnapshot,
        paste_focus: u64,
    ) -> Result<ClipboardPublication, ClipboardError> {
        let mut private_payloads = private_format_payloads()?;
        let generation = self.state.borrow().generation.wrapping_add(1).max(1);
        let publication = with_open_clipboard_owner(self.hwnd, || {
            let current_sequence = unsafe { GetClipboardSequenceNumber() };
            publish_if_sequence_current(expected_sequence, current_sequence, || {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(ClipboardError::Busy);
                }
                *self.state.borrow_mut() = ClipboardRenderState {
                    payload: payload.to_owned(),
                    target,
                    paste_focus,
                    generation,
                    ..ClipboardRenderState::default()
                };
                // A null handle advertises delayed rendering. Windows sends
                // WM_RENDERFORMAT only when a consumer actually requests text.
                unsafe {
                    let _ = SetClipboardData(u32::from(CF_UNICODETEXT), ptr::null_mut());
                    let _ = SetClipboardData(u32::from(CF_TEXT), ptr::null_mut());
                }
                for (format, payload) in &mut private_payloads {
                    let accepted = unsafe { SetClipboardData(*format, payload.handle) };
                    if accepted.is_null() {
                        unsafe {
                            let _ = EmptyClipboard();
                        }
                        return Err(ClipboardError::Allocation);
                    }
                    payload.release_to_clipboard();
                }
                Ok(ClipboardPublication {
                    generation,
                    replacement_sequence: unsafe { GetClipboardSequenceNumber() },
                })
            })
        })?
        .ok_or(ClipboardError::Superseded)?;
        if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) } == 0 {
            return Err(ClipboardError::Allocation);
        }
        Ok(publication)
    }

    fn await_target_read(
        &mut self,
        target_still_focused: impl Fn() -> bool,
        mut target_contains_payload: impl FnMut() -> bool,
    ) -> Result<ClipboardReadOutcome, ClipboardError> {
        let deadline = Instant::now() + PASTE_READ_ACK_TIMEOUT;
        loop {
            self.pump_messages();
            let (render_failed, any_rendered, target_requested) = {
                let state = self.state.borrow();
                (
                    state.render_failed,
                    state.any_rendered(),
                    state.target_requested,
                )
            };
            if render_failed {
                return Err(ClipboardError::DeliveryUnconfirmed);
            }
            if let Some(outcome) = acknowledged_read_outcome(
                any_rendered,
                target_requested,
                &mut target_contains_payload,
            ) {
                if outcome == ClipboardReadOutcome::TargetRead {
                    self.wait_until_clipboard_released(deadline);
                }
                self.let_reads_settle();
                return Ok(outcome);
            }
            if self.shutting_down.load(Ordering::Acquire)
                || !self.owns_clipboard()
                || !target_still_focused()
                || Instant::now() >= deadline
            {
                if !any_rendered {
                    return Ok(ClipboardReadOutcome::NoRead);
                }
                self.let_reads_settle();
                return Ok(if self.state.borrow().target_process_requested {
                    ClipboardReadOutcome::DispatchedUnverified
                } else {
                    ClipboardReadOutcome::ReadByUnknown
                });
            }
            thread::sleep(PASTE_READ_POLL_INTERVAL);
        }
    }

    /// Leaves the dictation on the clipboard as ordinary data, for a paste that
    /// may still be waiting in the target. Putting the previous contents back
    /// would make that late paste insert them in place of the dictation.
    fn keep_payload(&mut self, publication: ClipboardPublication) -> Result<bool, ClipboardError> {
        let mut payloads = vec![(
            u32::from(CF_UNICODETEXT),
            GlobalAllocation::from_utf16(&self.state.borrow().payload)?,
        )];
        payloads.extend(private_format_payloads()?);
        let kept = with_open_clipboard_owner(self.hwnd, || {
            // A newer Copy of the user wins here as well.
            if !self.owns_publication(publication) {
                return Ok(false);
            }
            if unsafe { EmptyClipboard() } == 0 {
                return Err(ClipboardError::Busy);
            }
            for (format, payload) in &mut payloads {
                if unsafe { SetClipboardData(*format, payload.handle) }.is_null() {
                    return Err(ClipboardError::Allocation);
                }
                payload.release_to_clipboard();
            }
            Ok(true)
        });
        // After a failure the delayed payload stays on offer to the target.
        if kept.is_ok() {
            self.state.borrow_mut().retire_payload();
        }
        kept
    }

    fn finish_publication(
        &mut self,
        snapshot: ClipboardSnapshot,
        publication: ClipboardPublication,
    ) -> Result<bool, ClipboardError> {
        // Revoke the temporary payload before restoration. The host can still
        // own the previous, already materialized formats after EmptyClipboard.
        self.state.borrow_mut().retire_payload();
        let generation = self.state.borrow().generation;
        let mut pending = PendingRestore {
            snapshot,
            publication,
            cleared_temporary_payload: false,
            remaining_idle_attempts: RESTORE_IDLE_ATTEMPTS,
        };
        let restored =
            restore_snapshot_if_owned(self.hwnd, generation, &mut pending, CLIPBOARD_OPEN_ATTEMPTS);
        if restored.is_err() {
            self.state.borrow_mut().pending_restore = Some(pending);
            // Retry on the existing message-pumped STA without touching a
            // clipboard owned by another capture/insertion transaction.
            if unsafe {
                SetTimer(
                    self.hwnd,
                    RESTORE_RETRY_TIMER,
                    RESTORE_RETRY_PERIOD_MS,
                    None,
                )
            } == 0
            {
                crate::diagnostic_line("clipboard_transaction restore=retry_timer_unavailable");
            }
        }
        restored
    }

    fn owns_clipboard(&self) -> bool {
        (unsafe { GetClipboardOwner() }) == self.hwnd
    }

    fn owns_publication(&self, publication: ClipboardPublication) -> bool {
        let generation = self.state.borrow().generation;
        publication_still_owned(
            publication,
            generation,
            unsafe { GetClipboardSequenceNumber() },
            unsafe { GetClipboardOwner() } as usize as u64,
            self.hwnd as usize as u64,
        )
    }

    fn let_reads_settle(&mut self) {
        while !self.shutting_down.load(Ordering::Acquire)
            && self
                .state
                .borrow()
                .last_render
                .is_some_and(|read| read.elapsed() < PASTE_READ_SETTLE)
        {
            self.pump_messages();
            thread::sleep(PASTE_READ_POLL_INTERVAL);
        }
    }

    fn wait_until_clipboard_released(&mut self, deadline: Instant) {
        while !self.shutting_down.load(Ordering::Acquire) && Instant::now() < deadline {
            if unsafe { OpenClipboard(self.hwnd) } != 0 {
                unsafe {
                    let _ = CloseClipboard();
                }
                return;
            }
            self.pump_messages();
            thread::sleep(PASTE_READ_POLL_INTERVAL);
        }
    }

    fn pump_messages(&mut self) {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                let _ = TranslateMessage(&raw const message);
                DispatchMessageW(&raw const message);
            }
        }
    }
}

fn restore_snapshot_if_owned(
    hwnd: HWND,
    active_generation: u64,
    pending: &mut PendingRestore,
    open_attempts: usize,
) -> Result<bool, ClipboardError> {
    let host_window = hwnd as usize as u64;
    let publication = pending.publication;
    if !publication_still_owned(
        publication,
        active_generation,
        unsafe { GetClipboardSequenceNumber() },
        unsafe { GetClipboardOwner() } as usize as u64,
        host_window,
    ) {
        return Ok(false);
    }
    with_open_clipboard_attempts(hwnd, open_attempts, || {
        restore_preserved_formats_if_publication_owned(
            &mut pending.snapshot.formats,
            &mut pending.cleared_temporary_payload,
            publication,
            active_generation,
            unsafe { GetClipboardSequenceNumber() },
            unsafe { GetClipboardOwner() } as usize as u64,
            host_window,
            || {
                if unsafe { EmptyClipboard() } == 0 {
                    Err(ClipboardError::Busy)
                } else {
                    Ok(())
                }
            },
            ClipboardFormatSnapshot::restore_to_clipboard,
        )
    })
}

fn retry_pending_restore(
    hwnd: HWND,
    state: &RefCell<ClipboardRenderState>,
    idle: bool,
) -> Result<(), ClipboardError> {
    let (active_generation, mut pending) = {
        let Ok(mut state) = state.try_borrow_mut() else {
            return Err(ClipboardError::Busy);
        };
        let Some(pending) = state.pending_restore.take() else {
            unsafe {
                KillTimer(hwnd, RESTORE_RETRY_TIMER);
            }
            return Ok(());
        };
        (state.generation, pending)
    };
    if idle {
        pending.remaining_idle_attempts = pending.remaining_idle_attempts.saturating_sub(1);
    }
    let result = restore_snapshot_if_owned(
        hwnd,
        active_generation,
        &mut pending,
        if idle { 1 } else { CLIPBOARD_OPEN_ATTEMPTS },
    );
    match result {
        Ok(_) => {
            unsafe {
                KillTimer(hwnd, RESTORE_RETRY_TIMER);
            }
            Ok(())
        }
        Err(error) => {
            if pending.remaining_idle_attempts == 0 {
                unsafe {
                    KillTimer(hwnd, RESTORE_RETRY_TIMER);
                }
                crate::diagnostic_line(&format!(
                    "clipboard_transaction restore=retry_limit error={error}"
                ));
            }
            state.borrow_mut().pending_restore = Some(pending);
            Err(error)
        }
    }
}

impl Drop for ClipboardPasteHost {
    fn drop(&mut self) {
        if let Err(error) = retry_pending_restore(self.hwnd, &self.state, false) {
            crate::diagnostic_line(&format!(
                "clipboard_transaction restore=failed after=shutdown error={error}"
            ));
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardReadOutcome {
    TargetVerified,
    TargetRead,
    /// A window of the target's process has read the payload.
    DispatchedUnverified,
    /// Somebody who did not name a window has read the payload. Chromium does
    /// that ahead of the page: while the page is busy, its paste is still to
    /// come, and it reads the clipboard again.
    ReadByUnknown,
    NoRead,
}

fn acknowledged_read_outcome(
    any_rendered: bool,
    target_requested: bool,
    mut target_contains_payload: impl FnMut() -> bool,
) -> Option<ClipboardReadOutcome> {
    if !any_rendered {
        // The editor can already contain the same text before the payload is available.
        None
    } else if target_requested {
        // The identified target already requested this exact payload. An
        // optional UIA provider must not delay that independent proof.
        Some(ClipboardReadOutcome::TargetRead)
    } else if target_contains_payload() {
        Some(ClipboardReadOutcome::TargetVerified)
    } else {
        None
    }
}

unsafe extern "system" fn clipboard_render_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = lparam as *const CREATESTRUCTW;
        if !create.is_null() {
            let state = unsafe { (*create).lpCreateParams } as isize;
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state);
            }
        }
    }
    let state =
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<ClipboardRenderState>;
    if message == WM_TIMER && wparam == RESTORE_RETRY_TIMER {
        if let Some(state) = unsafe { state.as_ref() }
            && let Ok(_transaction) = begin_clipboard_transaction()
        {
            let _ = retry_pending_restore(hwnd, state, true);
        }
        return 0;
    }
    let format = wparam as u32;
    if message != WM_RENDERFORMAT
        || ![u32::from(CF_TEXT), u32::from(CF_UNICODETEXT)].contains(&format)
    {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    }
    let Some(state) = (unsafe { state.as_ref() }) else {
        return 0;
    };
    let Ok(mut state) = state.try_borrow_mut() else {
        return 0;
    };
    if !state.accepts_render_requests {
        return 0;
    }

    let requester = unsafe { GetOpenClipboardWindow() };
    let mut requester_process_id = 0;
    if !requester.is_null() {
        unsafe {
            GetWindowThreadProcessId(requester, &mut requester_process_id);
        }
    }
    let requester_root = if requester.is_null() {
        requester
    } else {
        let root = unsafe { GetAncestor(requester, GA_ROOT) };
        if root.is_null() { requester } else { root }
    };
    let requester_root = requester_root as usize as u64;
    let request = classify_render_request(requester_process_id, requester_root, state.target);
    if request == RenderRequest::Foreign {
        // An identifiable background reader must not materialize dictation.
        // NULL remains compatible with targets that call OpenClipboard(NULL).
        if !state.foreign_render_logged {
            state.foreign_render_logged = true;
            crate::diagnostic_line(&format!(
                "clipboard_transaction action=render result=deferred_foreign requester_pid={requester_process_id} target_pid={}",
                state.target.process_id,
            ));
        }
        return 0;
    }
    if let Err(error) = crate::inject::verify_paste_focus(state.target, state.paste_focus) {
        state.retire_payload();
        state.render_failed = true;
        crate::diagnostic_line(&format!(
            "clipboard_transaction action=render result=destination_changed error={error}"
        ));
        return 0;
    }
    let target_window_match = request == RenderRequest::TargetWindow;
    let rendered = if format == u32::from(CF_TEXT) {
        let code_page = unsafe { GetACP() };
        render_ansi_payload(&state, code_page).inspect(|&delivered| {
            crate::diagnostic_line(&format!(
                "clipboard_transaction action=render format=CF_TEXT requester_pid={requester_process_id} target_pid={} ansi_code_page={code_page} lossy={}",
                state.target.process_id,
                !delivered,
            ));
            if delivered {
                state.ansi_renders = state.ansi_renders.saturating_add(1);
            }
        })
    } else {
        crate::diagnostic_line(&format!(
            "clipboard_transaction action=render requester_pid={requester_process_id} target_pid={} requester_root_hwnd={requester_root} target_hwnd={} target_match={target_window_match}",
            state.target.process_id, state.target.window_handle,
        ));
        render_payload(&mut state).map(|()| true)
    };
    match rendered {
        // A same-process helper can render the payload without proving a read by this window.
        Ok(true) => {
            state.target_requested |= target_window_match;
            state.target_process_requested |= requester_process_id != 0;
            state.last_render = Some(Instant::now());
        }
        Ok(false) => {}
        Err(_) => state.render_failed = true,
    }
    0
}

fn render_payload(state: &mut ClipboardRenderState) -> Result<(), ClipboardError> {
    if state.rendered {
        return Ok(());
    }
    let mut payload = GlobalAllocation::from_utf16(&state.payload)?;
    let accepted = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT), payload.handle) };
    if accepted.is_null() {
        return Err(ClipboardError::Allocation);
    }
    payload.release_to_clipboard();
    state.rendered = true;
    Ok(())
}

fn render_ansi_payload(
    state: &ClipboardRenderState,
    code_page: u32,
) -> Result<bool, ClipboardError> {
    let Some(bytes) = lossless_ansi_bytes(&state.payload, code_page)? else {
        // Keep Unicode available if the client can fall back to it. Do not
        // turn a request for a lossy representation into delivery evidence.
        return Ok(false);
    };
    let mut payload = GlobalAllocation::from_bytes(bytes.as_ptr(), bytes.len())?;
    let accepted = unsafe { SetClipboardData(u32::from(CF_TEXT), payload.handle) };
    if accepted.is_null() {
        return Err(ClipboardError::Allocation);
    }
    payload.release_to_clipboard();
    Ok(true)
}

/// Encode for CF_TEXT only if every UTF-16 code unit survives the round trip.
fn lossless_ansi_bytes(text: &str, code_page: u32) -> Result<Option<Vec<u8>>, ClipboardError> {
    let wide = text.encode_utf16().collect::<Vec<_>>();
    if wide.is_empty() {
        return Ok(Some(vec![0]));
    }
    let wide_len = i32::try_from(wide.len()).map_err(|_| ClipboardError::InvalidData)?;
    let needed = unsafe {
        WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            wide_len,
            ptr::null_mut(),
            0,
            ptr::null(),
            ptr::null_mut(),
        )
    };
    if needed <= 0 {
        return Err(ClipboardError::InvalidData);
    }
    let mut bytes = vec![0; needed as usize];
    let written = unsafe {
        WideCharToMultiByte(
            code_page,
            0,
            wide.as_ptr(),
            wide_len,
            bytes.as_mut_ptr(),
            needed,
            ptr::null(),
            ptr::null_mut(),
        )
    };
    if written != needed {
        return Err(ClipboardError::InvalidData);
    }
    let mut decoded = vec![0; wide.len()];
    let decoded_len = unsafe {
        MultiByteToWideChar(
            code_page,
            0,
            bytes.as_ptr(),
            written,
            decoded.as_mut_ptr(),
            wide_len,
        )
    };
    if decoded_len != wide_len || decoded != wide {
        return Ok(None);
    }
    bytes.push(0);
    Ok(Some(bytes))
}

#[derive(Debug, PartialEq, Eq)]
enum RenderRequest {
    TargetWindow,
    Compatible,
    Foreign,
}

fn classify_render_request(
    process_id: u32,
    root_window: u64,
    target: TargetSnapshot,
) -> RenderRequest {
    if request_is_from_target_window(root_window, target.window_handle) {
        RenderRequest::TargetWindow
    } else if process_id == 0 || process_id == target.process_id {
        RenderRequest::Compatible
    } else {
        RenderRequest::Foreign
    }
}

fn request_is_from_target(
    requester_process_id: u32,
    target_process_id: u32,
    requester_root_window: u64,
    target_window: u64,
) -> bool {
    (requester_process_id != 0 && requester_process_id == target_process_id)
        || request_is_from_target_window(requester_root_window, target_window)
}

fn request_is_from_target_window(requester_root_window: u64, target_window: u64) -> bool {
    requester_root_window != 0 && requester_root_window == target_window
}

impl ClipboardApartment {
    pub fn initialize() -> Result<Self, ClipboardError> {
        let result = unsafe { OleInitialize(ptr::null()) };
        if result < 0 {
            return Err(ClipboardError::Ole(result));
        }
        Ok(Self { initialized: true })
    }
}

impl Drop for ClipboardApartment {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                OleUninitialize();
            }
        }
    }
}

pub fn set_text(text: &str) -> Result<(), ClipboardError> {
    let _transaction = begin_clipboard_transaction()?;
    set_text_unlocked(&ClipboardCaptureOwner::create()?, text)
}

fn set_private_text_if_current(
    owner: &ClipboardCaptureOwner,
    text: &str,
    expected_sequence: u32,
    private_sequence: &mut Option<u32>,
) -> Result<u32, ClipboardError> {
    // Allocate before opening or modifying the clipboard. Compare and write
    // must share one OpenClipboard transaction, including partial failures.
    let mut payloads = vec![(
        u32::from(CF_UNICODETEXT),
        GlobalAllocation::from_utf16(text)?,
    )];
    payloads.extend(private_format_payloads()?);
    let mut changed = false;
    let publication = with_open_clipboard_owner(owner.hwnd, || {
        publish_if_sequence_current(
            expected_sequence,
            unsafe { GetClipboardSequenceNumber() },
            || {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(ClipboardError::Busy);
                }
                changed = true;
                let result = payloads.iter_mut().try_for_each(|(format, payload)| {
                    if unsafe { SetClipboardData(*format, payload.handle) }.is_null() {
                        return Err(ClipboardError::Allocation);
                    }
                    payload.release_to_clipboard();
                    Ok(())
                });
                // This remains our mutation on partial failure. Capture its
                // sequence while foreign writers are still excluded.
                let owned = unsafe { GetClipboardSequenceNumber() };
                *private_sequence = Some(owned);
                result.map(|()| owned)
            },
        )
    });
    let settled = if changed {
        match owner.settled_sequence() {
            Ok(sequence) => {
                *private_sequence = Some(sequence);
                Some(sequence)
            }
            Err(error) => {
                // Without a proven post-close owner, do not adopt a new token
                // or restore our snapshot over possibly newer clipboard data.
                *private_sequence = None;
                crate::diagnostic_line(&format!(
                    "clipboard_capture settlement=failed error={error}"
                ));
                return Err(ClipboardError::Superseded);
            }
        }
    } else {
        None
    };
    publication?.ok_or(ClipboardError::Superseded)?;
    settled.ok_or(ClipboardError::Superseded)
}

fn set_text_unlocked(owner: &ClipboardCaptureOwner, text: &str) -> Result<(), ClipboardError> {
    let mut payloads = vec![(
        u32::from(CF_UNICODETEXT),
        GlobalAllocation::from_utf16(text)?,
    )];

    // EmptyClipboard gives ownership to the window passed to OpenClipboard.
    with_open_clipboard_owner(owner.hwnd, || {
        if unsafe { EmptyClipboard() } == 0 {
            return Err(ClipboardError::Busy);
        }
        for (format, payload) in &mut payloads {
            let accepted = unsafe { SetClipboardData(*format, payload.handle) };
            if accepted.is_null() {
                // Remove any formats already transferred during this transaction.
                // EmptyClipboard owns and releases those handles now.
                unsafe {
                    let _ = EmptyClipboard();
                }
                return Err(ClipboardError::Allocation);
            }
            payload.release_to_clipboard();
        }
        Ok(())
    })
}

fn private_format_payloads() -> Result<Vec<(u32, GlobalAllocation)>, ClipboardError> {
    let definitions = [
        ("ExcludeClipboardContentFromMonitorProcessing", 1_u32),
        ("CanIncludeInClipboardHistory", 0_u32),
        ("CanUploadToCloudClipboard", 0_u32),
    ];
    definitions
        .into_iter()
        .map(|(name, value)| {
            let wide = name.encode_utf16().chain([0]).collect::<Vec<_>>();
            let format = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
            if format == 0 {
                return Err(ClipboardError::Allocation);
            }
            Ok((format, GlobalAllocation::from_u32(value)?))
        })
        .collect()
}

struct GlobalAllocation {
    handle: *mut c_void,
}

impl GlobalAllocation {
    fn from_utf16(text: &str) -> Result<Self, ClipboardError> {
        let utf16 = text.encode_utf16().chain([0]).collect::<Vec<_>>();
        Self::from_bytes(
            utf16.as_ptr().cast::<u8>(),
            utf16.len() * mem::size_of::<u16>(),
        )
    }

    fn from_u32(value: u32) -> Result<Self, ClipboardError> {
        Self::from_bytes((&raw const value).cast::<u8>(), mem::size_of::<u32>())
    }

    fn from_bytes(source: *const u8, bytes: usize) -> Result<Self, ClipboardError> {
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if handle.is_null() {
            return Err(ClipboardError::Allocation);
        }
        let allocation = Self { handle };
        let destination = unsafe { GlobalLock(allocation.handle) }.cast::<u8>();
        if destination.is_null() {
            return Err(ClipboardError::Allocation);
        }
        unsafe {
            ptr::copy_nonoverlapping(source, destination, bytes);
            let _ = GlobalUnlock(allocation.handle);
        }
        Ok(allocation)
    }

    fn release_to_clipboard(&mut self) {
        self.handle = ptr::null_mut();
    }
}

impl Drop for GlobalAllocation {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = GlobalFree(self.handle);
            }
        }
    }
}

fn get_text_while_open() -> Result<String, ClipboardError> {
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT.into()) };
    if handle.is_null() {
        return Err(ClipboardError::NoText);
    }
    let pointer = unsafe { GlobalLock(handle) }.cast::<u16>();
    if pointer.is_null() {
        return Err(ClipboardError::InvalidData);
    }
    let units = unsafe { GlobalSize(handle) } / mem::size_of::<u16>();
    let slice = unsafe { std::slice::from_raw_parts(pointer, units) };
    let length = slice.iter().position(|unit| *unit == 0).unwrap_or(units);
    let text = String::from_utf16(&slice[..length]).map_err(|_| ClipboardError::InvalidData);
    unsafe {
        let _ = GlobalUnlock(handle);
    }
    text
}

fn get_target_copied_text(
    original_sequence: u32,
    target: TargetSnapshot,
    owned_sequence: &mut Option<u32>,
) -> Result<(String, u32), ClipboardError> {
    with_read_only_clipboard(|| {
        let owner = unsafe { GetClipboardOwner() };
        let mut owner_pid = 0;
        let owner_root = if owner.is_null() {
            owner
        } else {
            unsafe {
                GetWindowThreadProcessId(owner, &mut owner_pid);
            }
            unsafe { GetAncestor(owner, GA_ROOT) }
        };
        acquire_target_copy(
            original_sequence,
            unsafe { GetClipboardSequenceNumber() },
            request_is_from_target(
                owner_pid,
                target.process_id,
                owner_root as usize as u64,
                target.window_handle,
            ),
            || {
                let text = get_text_while_open();
                // Delayed rendering can advance this sequence while the
                // clipboard is open, but no foreign Copy can interleave.
                let sequence = unsafe { GetClipboardSequenceNumber() };
                *owned_sequence = Some(sequence);
                text.map(|text| (text, sequence))
            },
        )
    })
}

fn acquire_target_copy<T>(
    original_sequence: u32,
    current_sequence: u32,
    owner_is_target: bool,
    read: impl FnOnce() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    // The first observed change may be EmptyClipboard while the source still
    // holds the lock. Anchor to its completed publication here, but only when
    // the actual owner identifies the target. Unknown/foreign Copy is never
    // adopted, inspected or later restored over.
    if current_sequence == original_sequence || !owner_is_target {
        return Err(ClipboardError::Superseded);
    }
    read()
}

pub fn capture_selection(
    target: TargetSnapshot,
    send_direct_copy: impl FnOnce() -> Result<(), ClipboardError>,
    send_shortcut_copy: impl FnOnce() -> Result<(), ClipboardError>,
) -> Result<ClipboardCapture, ClipboardError> {
    let _transaction = begin_clipboard_transaction()?;
    let target_still_focused = || crate::target::checked_text_focus(target).is_ok();
    let _apartment = ClipboardApartment::initialize()?;
    let owner = ClipboardCaptureOwner::create()?;
    let (snapshot, original_sequence) = ClipboardSnapshot::capture_consistent()?;
    if !target_still_focused() {
        return Err(ClipboardError::TargetChanged);
    }

    if unsafe { GetClipboardSequenceNumber() } != original_sequence {
        return Err(ClipboardError::Superseded);
    }
    let mut retry_sequence = original_sequence;
    if let Err(error @ (ClipboardError::TargetChanged | ClipboardError::Protected)) =
        send_direct_copy()
    {
        return Err(error);
    }

    // WM_COPY is synchronous, so an unchanged sequence can fall through
    // immediately. A changed-but-unreadable clipboard is also not a terminal
    // failure: restore the user's clipboard and still try the application's
    // normal keyboard command.
    if unsafe { GetClipboardSequenceNumber() } != original_sequence {
        match finish_copy_attempt(
            &snapshot,
            &owner,
            target,
            original_sequence,
            ClipboardCaptureMethod::WindowMessage,
            Duration::ZERO,
            Duration::from_millis(250),
            &mut retry_sequence,
        ) {
            Ok(captured) => return Ok(captured),
            Err(error) if is_retryable_capture_error(&error) => {
                crate::diagnostic_line(&format!(
                    "clipboard_capture method=window_message result=retry error={error}"
                ));
            }
            Err(error) => return Err(error),
        }
    }

    if !target_still_focused() {
        return Err(ClipboardError::TargetChanged);
    }
    let shortcut_sequence = unsafe { GetClipboardSequenceNumber() };
    if shortcut_sequence != retry_sequence {
        return Err(ClipboardError::Superseded);
    }
    send_shortcut_copy()?;
    finish_copy_attempt(
        &snapshot,
        &owner,
        target,
        shortcut_sequence,
        ClipboardCaptureMethod::Shortcut,
        Duration::from_millis(1_500),
        Duration::from_millis(800),
        &mut retry_sequence,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_copy_attempt(
    snapshot: &ClipboardSnapshot,
    owner: &ClipboardCaptureOwner,
    target: TargetSnapshot,
    original_sequence: u32,
    method: ClipboardCaptureMethod,
    change_timeout: Duration,
    read_timeout: Duration,
    retry_sequence: &mut u32,
) -> Result<ClipboardCapture, ClipboardError> {
    let deadline = Instant::now() + change_timeout;
    let target_still_focused = || crate::target::checked_text_focus(target).is_ok();
    loop {
        let current = unsafe { GetClipboardSequenceNumber() };
        if current != original_sequence {
            break;
        }
        if !target_still_focused() {
            return Err(ClipboardError::TargetChanged);
        }
        if Instant::now() >= deadline {
            return Err(ClipboardError::CopyTimeout);
        }
        thread::sleep(Duration::from_millis(5));
    }
    let stable_for = if method == ClipboardCaptureMethod::Shortcut {
        Duration::from_millis(40)
    } else {
        Duration::from_millis(20)
    };
    let mut private_sequence = None;
    let text = claim_copied_text(
        owner,
        target,
        original_sequence,
        stable_for,
        read_timeout,
        &mut private_sequence,
    );
    match text {
        Ok(text) => {
            if let Some(sequence) = private_sequence {
                *retry_sequence = snapshot
                    .restore_sequence_if_current(owner, sequence)?
                    .ok_or(ClipboardError::Superseded)?;
            }
            Ok(ClipboardCapture { text, method })
        }
        Err(error) => {
            if let Some(sequence) = private_sequence {
                *retry_sequence = snapshot
                    .restore_sequence_if_current(owner, sequence)?
                    .ok_or(ClipboardError::Superseded)?;
            }
            Err(error)
        }
    }
}

fn claim_copied_text(
    owner: &ClipboardCaptureOwner,
    target: TargetSnapshot,
    original_sequence: u32,
    stable_for: Duration,
    timeout: Duration,
    private_sequence: &mut Option<u32>,
) -> Result<String, ClipboardError> {
    claim_copied_text_using(
        &|| crate::target::checked_text_focus(target).is_ok(),
        stable_for,
        timeout,
        private_sequence,
        |owned| get_target_copied_text(original_sequence, target, owned),
        |text, sequence, private| set_private_text_if_current(owner, text, sequence, private),
        || unsafe { GetClipboardSequenceNumber() },
    )
}

fn claim_copied_text_using(
    target_still_focused: &impl Fn() -> bool,
    stable_for: Duration,
    timeout: Duration,
    private_sequence: &mut Option<u32>,
    mut read: impl FnMut(&mut Option<u32>) -> Result<(String, u32), ClipboardError>,
    mut publish: impl FnMut(&str, u32, &mut Option<u32>) -> Result<u32, ClipboardError>,
    current_sequence: impl Fn() -> u32,
) -> Result<String, ClipboardError> {
    let deadline = Instant::now() + timeout;
    loop {
        if !target_still_focused() {
            return Err(ClipboardError::TargetChanged);
        }

        // A source commonly increments the sequence at EmptyClipboard, before
        // delayed rendering has made CF_UNICODETEXT readable. Keep polling the
        // actual text instead of treating that transient gap as a failed Copy.
        let (text, copied_sequence) = match read(private_sequence) {
            Ok(text) => text,
            Err(error) if is_transient_read_error(&error) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(error) => {
                if error == ClipboardError::Superseded {
                    *private_sequence = None;
                }
                return Err(error);
            }
        };
        if !target_still_focused() {
            // The read can wait for delayed rendering. With focus gone we
            // cannot distinguish this candidate from the user's newer Copy.
            *private_sequence = None;
            return Err(ClipboardError::TargetChanged);
        }

        // A foreign Copy command cannot attach the Windows privacy formats.
        // Re-own the same payload when possible, but never discard an already
        // captured selection merely because a privacy format registration or
        // clipboard transaction failed. The original snapshot is restored on
        // both paths.
        *private_sequence = Some(copied_sequence);
        let published = publish(&text, copied_sequence, private_sequence);
        if let Err(error) = published {
            if error == ClipboardError::Superseded {
                *private_sequence = None;
                return Err(error);
            }
            crate::diagnostic_line(&format!(
                "clipboard_capture privacy_marking=failed error={error}"
            ));
            return Ok(text);
        }
        let owned = published.expect("publication succeeded");
        *private_sequence = Some(owned);
        if stable_for.is_zero() {
            return Ok(text);
        }

        let stable_since = Instant::now();
        loop {
            if !target_still_focused() {
                return Err(ClipboardError::TargetChanged);
            }
            if stable_since.elapsed() >= stable_for || Instant::now() >= deadline {
                return Ok(text);
            }
            thread::sleep(Duration::from_millis(3));
            if current_sequence() != owned {
                *private_sequence = None;
                return Err(ClipboardError::Superseded);
            }
        }
    }
}

fn is_transient_read_error(error: &ClipboardError) -> bool {
    matches!(
        error,
        ClipboardError::Busy | ClipboardError::NoText | ClipboardError::InvalidData
    )
}

fn is_retryable_capture_error(error: &ClipboardError) -> bool {
    matches!(
        error,
        ClipboardError::Busy
            | ClipboardError::NoText
            | ClipboardError::CopyTimeout
            | ClipboardError::InvalidData
    )
}

fn clipboard_sequence_still_owned(expected_sequence: u32, current_sequence: u32) -> bool {
    expected_sequence == current_sequence
}

fn settled_capture_sequence(
    owned_window: u64,
    observed_owner: u64,
    settled_sequence: u32,
) -> Result<u32, ClipboardError> {
    if owned_window != 0 && observed_owner == owned_window {
        Ok(settled_sequence)
    } else {
        Err(ClipboardError::Superseded)
    }
}

fn publish_precondition_holds(expected_sequence: u32, current_sequence: u32) -> bool {
    expected_sequence == current_sequence
}

fn publish_if_sequence_current<T>(
    expected_sequence: u32,
    current_sequence: u32,
    publish: impl FnOnce() -> Result<T, ClipboardError>,
) -> Result<Option<T>, ClipboardError> {
    if !publish_precondition_holds(expected_sequence, current_sequence) {
        return Ok(None);
    }
    publish().map(Some)
}

fn publication_still_owned(
    publication: ClipboardPublication,
    active_generation: u64,
    _current_sequence: u32,
    current_owner_window: u64,
    host_window: u64,
) -> bool {
    publication.generation == active_generation
        && current_owner_window != 0
        && current_owner_window == host_window
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardPasteDisposition {
    /// The focused target's observable text changed by the exact payload and
    /// the previous IDataObject was restored.
    VerifiedAndRestored,
    /// The target was verified, then a newer clipboard owner took over.
    VerifiedAndSuperseded,
    /// The target was verified; restoring the previous clipboard then failed.
    /// The text is delivered.
    VerifiedRestoreFailed,
    /// The target window requested the exact delayed-rendered payload and the
    /// previous IDataObject was restored without overwriting a newer Copy.
    PayloadReadAndRestored,
    /// The target read the payload; restoring the previous clipboard then
    /// failed. The text is delivered.
    PayloadReadRestoreFailed,
    /// The target requested the payload, then another clipboard owner took
    /// over. Its newer contents are preserved and must never be overwritten.
    PayloadReadAndSuperseded,
    /// A reader materialized the payload and the previous clipboard was
    /// restored. The target's own read could not be independently verified.
    DispatchedUnverifiedAndRestored,
    /// The payload was read, and nothing shows that the text has arrived. It
    /// stays on the clipboard, where a late paste still finds it.
    DispatchedUnverifiedAndKept,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardPasteReceipt {
    pub original_sequence: u32,
    pub replacement_sequence: u32,
    pub settled_sequence: u32,
    pub disposition: ClipboardPasteDisposition,
    /// How many times a consumer asked for the payload as ANSI text.
    pub ansi_renders: u32,
    /// The process that owns the clipboard once the transaction settled.
    pub settled_owner_process_id: u32,
}

/// Executes one serialized compatibility transaction for targets that expose
/// no acknowledged native adapter. The previous OLE IDataObject is captured
/// before the private delayed-rendered payload is published. Restoration is
/// attempted only after the target has read the payload and only while this
/// host is still the clipboard owner; a concurrent user Copy always wins.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_paste<Baseline>(
    host: &mut ClipboardPasteHost,
    target_still_focused: impl Fn() -> bool,
    mut target_contains_payload: impl FnMut(&Baseline) -> bool,
    target_answers: impl Fn() -> bool,
    validate_before_publish: impl FnOnce() -> Result<Option<Baseline>, ClipboardError>,
    send_paste: impl FnOnce(&dyn Fn() -> bool) -> Result<(), ClipboardError>,
    on_dispatched: &mut dyn FnMut(),
    target: TargetSnapshot,
    paste_focus: u64,
    payload: &str,
) -> Result<ClipboardPasteReceipt, ClipboardError> {
    // The insertion adapter owns the transaction guard across route selection
    // and dispatch, so a capture cannot race a native insertion either.
    if host.shutting_down.load(Ordering::Acquire) || !target_still_focused() {
        return Err(ClipboardError::TargetChanged);
    }
    retry_pending_restore(host.hwnd, &host.state, false)?;
    let (snapshot, original_sequence) = ClipboardSnapshot::capture_consistent()?;
    // Capturing delayed clipboard formats can take time. Revalidate before
    // publishing, while no background reader can request this dictation.
    let baseline = validate_before_publish()?;
    if host.shutting_down.load(Ordering::Acquire) {
        return Err(ClipboardError::TargetChanged);
    }
    let previous_generation = host.state.borrow().generation;
    let publication =
        match host.publish_if_unchanged(original_sequence, payload, target, paste_focus) {
            Ok(publication) => publication,
            Err(error) => {
                // Even failure cleanup must check ownership inside OpenClipboard.
                // Sampling a sequence after an outside owner check could adopt a
                // newer user Copy as if it were our failed publication.
                let generation = host.state.borrow().generation;
                if generation != previous_generation {
                    let failed_publication = ClipboardPublication {
                        generation,
                        replacement_sequence: original_sequence,
                    };
                    let _ = host.finish_publication(snapshot, failed_publication)?;
                }
                return Err(error);
            }
        };
    let replacement_sequence = publication.replacement_sequence;

    if !target_still_focused() {
        let _ = host.finish_publication(snapshot, publication)?;
        return Err(ClipboardError::TargetChanged);
    }
    let publication_is_current =
        || !host.shutting_down.load(Ordering::Acquire) && host.owns_publication(publication);
    let dispatch = if publication_is_current() {
        send_paste(&|| {
            if !publication_is_current() {
                return false;
            }
            // Arm rendering after shortcut preparation, just before sending
            // the keys. The state borrow ends before native dispatch.
            host.state.borrow_mut().accepts_render_requests = true;
            true
        })
    } else {
        Err(ClipboardError::Superseded)
    };
    let outcome = await_paste_read(dispatch, on_dispatched, || {
        host.await_target_read(target_still_focused, || {
            baseline.as_ref().is_some_and(&mut target_contains_payload)
        })
    });
    let ansi_renders = host.state.borrow().ansi_renders;
    let restored = if previous_contents_may_return(&outcome, &target_answers) {
        host.finish_publication(snapshot, publication)
    } else {
        let kept = host.keep_payload(publication);
        crate::diagnostic_line(&format!(
            "clipboard_transaction action=keep_dictation outcome={outcome:?} result={kept:?}"
        ));
        Ok(false)
    };
    if outcome.is_err()
        && let Err(restore_error) = &restored
    {
        crate::diagnostic_line(&format!(
            "clipboard_transaction restore=failed after=paste_error error={restore_error}"
        ));
    }
    let disposition = settled_disposition(outcome?, restored)?;

    let settled_owner_process_id = {
        let owner = unsafe { GetClipboardOwner() };
        let mut process_id = 0;
        if !owner.is_null() {
            unsafe {
                GetWindowThreadProcessId(owner, &mut process_id);
            }
        }
        process_id
    };
    Ok(ClipboardPasteReceipt {
        original_sequence,
        replacement_sequence,
        settled_sequence: unsafe { GetClipboardSequenceNumber() },
        disposition,
        ansi_renders,
        settled_owner_process_id,
    })
}

/// Whether the clipboard can get its previous contents back.
///
/// A paste shortcut that was sent cannot be called back. Until the target has
/// read the dictation, the paste may still be waiting there, and it takes what
/// the clipboard holds at that later moment. Restoring by the clock alone
/// inserted the previous contents in place of the dictation.
fn previous_contents_may_return(
    outcome: &Result<ClipboardReadOutcome, ClipboardError>,
    target_answers: impl Fn() -> bool,
) -> bool {
    match outcome {
        Ok(ClipboardReadOutcome::TargetVerified | ClipboardReadOutcome::TargetRead) => true,
        // A target that also handles its messages has got past the shortcut.
        Ok(ClipboardReadOutcome::DispatchedUnverified) => target_answers(),
        Ok(ClipboardReadOutcome::ReadByUnknown | ClipboardReadOutcome::NoRead)
        | Err(ClipboardError::DeliveryUnconfirmed) => false,
        // Nothing was sent.
        Err(_) => true,
    }
}

fn await_paste_read(
    dispatch: Result<(), ClipboardError>,
    on_dispatched: &mut dyn FnMut(),
    await_read: impl FnOnce() -> Result<ClipboardReadOutcome, ClipboardError>,
) -> Result<ClipboardReadOutcome, ClipboardError> {
    match dispatch {
        Ok(()) => {
            on_dispatched();
            await_read()
        }
        Err(ClipboardError::DeliveryUnconfirmed) => {
            // A partial shortcut may have queued the paste key. Restoring now
            // could give that paste the previous contents instead of the payload.
            match await_read()? {
                outcome @ (ClipboardReadOutcome::TargetVerified
                | ClipboardReadOutcome::TargetRead) => Ok(outcome),
                ClipboardReadOutcome::DispatchedUnverified
                | ClipboardReadOutcome::ReadByUnknown
                | ClipboardReadOutcome::NoRead => Err(ClipboardError::DeliveryUnconfirmed),
            }
        }
        Err(error) => Err(error),
    }
}

/// What a finished paste means once the attempt to restore the user's
/// previous clipboard is known.
///
/// Once the target has read the payload the words are delivered. Failing to
/// put the previous clipboard back afterwards is a separate problem: it is
/// logged and reported as such, never as "not delivered" — that told the
/// user to paste again and produced the text twice.
fn settled_disposition(
    outcome: ClipboardReadOutcome,
    restored: Result<bool, ClipboardError>,
) -> Result<ClipboardPasteDisposition, ClipboardError> {
    match outcome {
        ClipboardReadOutcome::TargetVerified => Ok(match restored {
            Ok(true) => ClipboardPasteDisposition::VerifiedAndRestored,
            Ok(false) => ClipboardPasteDisposition::VerifiedAndSuperseded,
            Err(error) => {
                crate::diagnostic_line(&format!(
                    "clipboard_transaction restore=failed after=verified error={error}"
                ));
                ClipboardPasteDisposition::VerifiedRestoreFailed
            }
        }),
        ClipboardReadOutcome::TargetRead => Ok(match restored {
            Ok(true) => ClipboardPasteDisposition::PayloadReadAndRestored,
            // A newer clipboard owner is user/external state. Never overwrite
            // it merely to reconstruct our earlier snapshot.
            Ok(false) => ClipboardPasteDisposition::PayloadReadAndSuperseded,
            Err(error) => {
                crate::diagnostic_line(&format!(
                    "clipboard_transaction restore=failed after=payload_read error={error}"
                ));
                ClipboardPasteDisposition::PayloadReadRestoreFailed
            }
        }),
        ClipboardReadOutcome::DispatchedUnverified if restored == Ok(true) => {
            Ok(ClipboardPasteDisposition::DispatchedUnverifiedAndRestored)
        }
        ClipboardReadOutcome::ReadByUnknown => {
            Ok(ClipboardPasteDisposition::DispatchedUnverifiedAndKept)
        }
        ClipboardReadOutcome::DispatchedUnverified | ClipboardReadOutcome::NoRead => {
            if let Err(error) = restored {
                crate::diagnostic_line(&format!(
                    "clipboard_transaction restore=failed after=dispatched_unverified error={error}"
                ));
            }
            // A submitted shortcut cannot be recalled. Without a target read
            // acknowledgement even a successful restore leaves it ambiguous.
            Err(ClipboardError::DeliveryUnconfirmed)
        }
    }
}

struct ClipboardFormatSnapshot {
    format: u32,
    handle: HANDLE,
}

impl ClipboardFormatSnapshot {
    fn release_to_clipboard(&mut self) {
        self.handle = ptr::null_mut();
    }

    fn restore_to_clipboard(&mut self) -> Result<(), ClipboardError> {
        if self.handle.is_null() {
            return Ok(());
        }
        let accepted = unsafe { SetClipboardData(self.format, self.handle) };
        if accepted.is_null() {
            return Err(ClipboardError::Allocation);
        }
        self.release_to_clipboard();
        Ok(())
    }
}

impl Drop for ClipboardFormatSnapshot {
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        let tymed = match self.format as u16 {
            CF_BITMAP | CF_PALETTE => TYMED_GDI,
            CF_METAFILEPICT => TYMED_MFPICT,
            CF_ENHMETAFILE => TYMED_ENHMF,
            _ => TYMED_HGLOBAL,
        } as u32;
        let mut medium = STGMEDIUM {
            tymed,
            u: STGMEDIUM_0 {
                hGlobal: self.handle,
            },
            pUnkForRelease: ptr::null_mut(),
        };
        unsafe {
            ReleaseStgMedium(&raw mut medium);
        }
        self.handle = ptr::null_mut();
    }
}

/// Registered formats that programs exchange, unlike their private ones.
fn is_content_format(format: u32) -> bool {
    let mut name = [0_u16; 64];
    // SAFETY: the buffer and its length belong together.
    let length = unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
    let Some(name) = usize::try_from(length)
        .ok()
        .and_then(|length| name.get(..length))
    else {
        return false;
    };
    matches!(
        String::from_utf16_lossy(name).to_ascii_lowercase().as_str(),
        "html format"
            | "rich text format"
            | "png"
            | "image/png"
            | "jfif"
            | "gif"
            | "filenamew"
            | "shell idlist array"
    )
}

struct ClipboardSnapshot {
    formats: Vec<ClipboardFormatSnapshot>,
}

fn collect_preservable_formats<T>(
    advertised_formats: impl IntoIterator<Item = u32>,
    is_content: impl Fn(u32) -> bool,
    mut preserve: impl FnMut(u32) -> Result<Option<T>, ClipboardError>,
) -> Result<Vec<T>, ClipboardError> {
    /// The first number Windows gives to a format an application registers.
    const FIRST_REGISTERED_FORMAT: u32 = 0xC000;

    let mut skipped = false;
    let mut formats = Vec::new();
    for format in advertised_formats {
        match preserve(format)? {
            Some(preserved) => formats.push(preserved),
            // An application may announce a private format and then not supply
            // it. Nobody can read it, so nothing is lost without it. A
            // standard format is the user's content, and so are formatted
            // text, pictures and files.
            None if format >= FIRST_REGISTERED_FORMAT && !is_content(format) => skipped = true,
            None => return Err(ClipboardError::InvalidData),
        }
    }
    if skipped && formats.is_empty() {
        return Err(ClipboardError::InvalidData);
    }
    Ok(formats)
}

fn restore_preserved_formats_if_current<T>(
    formats: &mut [T],
    expected_sequence: u32,
    current_sequence: u32,
    mut empty_clipboard: impl FnMut() -> Result<(), ClipboardError>,
    restore_format: impl FnMut(&mut T) -> Result<(), ClipboardError>,
) -> Result<bool, ClipboardError> {
    if !clipboard_sequence_still_owned(expected_sequence, current_sequence) {
        return Ok(false);
    }
    empty_clipboard()?;
    restore_formats(formats, restore_format)?;
    Ok(true)
}

fn retry_capture_restore_if_current<T>(
    formats: &mut [T],
    expected_sequence: u32,
    owner_window: u64,
    observed_owner: u64,
    current_sequence: u32,
    restore_format: impl FnMut(&mut T) -> Result<(), ClipboardError>,
) -> Result<bool, ClipboardError> {
    if settled_capture_sequence(owner_window, observed_owner, current_sequence)
        != Ok(expected_sequence)
    {
        return Ok(false);
    }
    restore_formats(formats, restore_format)?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn restore_preserved_formats_if_publication_owned<T>(
    formats: &mut [T],
    cleared_temporary_payload: &mut bool,
    publication: ClipboardPublication,
    active_generation: u64,
    current_sequence: u32,
    current_owner_window: u64,
    host_window: u64,
    mut empty_clipboard: impl FnMut() -> Result<(), ClipboardError>,
    restore_format: impl FnMut(&mut T) -> Result<(), ClipboardError>,
) -> Result<bool, ClipboardError> {
    if !publication_still_owned(
        publication,
        active_generation,
        current_sequence,
        current_owner_window,
        host_window,
    ) {
        return Ok(false);
    }
    // Keep successfully restored formats visible while retrying the rest.
    // The host still owns the clipboard and can publish the remaining handles.
    if !*cleared_temporary_payload {
        empty_clipboard()?;
        *cleared_temporary_payload = true;
    }
    restore_formats(formats, restore_format)?;
    Ok(true)
}

fn restore_formats<T>(
    formats: &mut [T],
    mut restore_format: impl FnMut(&mut T) -> Result<(), ClipboardError>,
) -> Result<(), ClipboardError> {
    let mut first_failure = None;
    for format in formats {
        // The previous clipboard has been emptied. Restore every available
        // format even when an individual write fails.
        if let Err(error) = restore_format(format) {
            first_failure.get_or_insert(error);
        }
    }
    first_failure.map_or(Ok(()), Err)
}

impl ClipboardSnapshot {
    fn capture_consistent() -> Result<(Self, u32), ClipboardError> {
        for _ in 0..4 {
            let before = unsafe { GetClipboardSequenceNumber() };
            let snapshot = Self::capture()?;
            let after = unsafe { GetClipboardSequenceNumber() };
            if before == after {
                return Ok((snapshot, before));
            }
        }
        Err(ClipboardError::Busy)
    }

    fn capture() -> Result<Self, ClipboardError> {
        with_read_only_clipboard(|| {
            let mut advertised_formats = Vec::new();
            let mut previous = 0;
            loop {
                let format = unsafe {
                    SetLastError(ERROR_SUCCESS);
                    EnumClipboardFormats(previous)
                };
                if format == 0 {
                    let error = unsafe { GetLastError() };
                    if error != ERROR_SUCCESS {
                        crate::diagnostic_line(&format!(
                            "clipboard_snapshot result=failed reason=format_enumeration error={error}"
                        ));
                        return Err(ClipboardError::InvalidData);
                    }
                    break;
                }
                advertised_formats.push(format);
                previous = format;
            }

            let formats = collect_preservable_formats(
                advertised_formats,
                is_content_format,
                |format| {
                    let clipboard_handle = unsafe { GetClipboardData(format) };
                    if clipboard_handle.is_null() {
                        crate::diagnostic_line(&format!(
                            "clipboard_snapshot format={format} result=skipped_or_failed reason=unavailable"
                        ));
                        return Ok(None);
                    }
                    let clipboard_format =
                        u16::try_from(format).map_err(|_| ClipboardError::InvalidData)?;
                    let duplicated = unsafe {
                        OleDuplicateData(clipboard_handle, clipboard_format, GMEM_MOVEABLE)
                    };
                    if duplicated.is_null() {
                        crate::diagnostic_line(&format!(
                            "clipboard_snapshot format={format} result=failed reason=not_duplicable"
                        ));
                        return Err(ClipboardError::Allocation);
                    }
                    Ok(Some(ClipboardFormatSnapshot {
                        format,
                        handle: duplicated,
                    }))
                },
            )?;
            Ok(Self { formats })
        })
    }

    fn prepare_restore(&self) -> Result<Vec<ClipboardFormatSnapshot>, ClipboardError> {
        self.formats
            .iter()
            .map(|format| {
                let duplicated =
                    unsafe { OleDuplicateData(format.handle, format.format as u16, GMEM_MOVEABLE) };
                if duplicated.is_null() {
                    return Err(ClipboardError::Allocation);
                }
                Ok(ClipboardFormatSnapshot {
                    format: format.format,
                    handle: duplicated,
                })
            })
            .collect()
    }

    fn restore_sequence_if_current(
        &self,
        owner: &ClipboardCaptureOwner,
        expected_sequence: u32,
    ) -> Result<Option<u32>, ClipboardError> {
        let mut formats = self.prepare_restore()?;
        let mut cleared = false;
        let mut restored = with_open_clipboard_owner(owner.hwnd, || {
            let current_sequence = unsafe { GetClipboardSequenceNumber() };
            restore_preserved_formats_if_current(
                &mut formats,
                expected_sequence,
                current_sequence,
                || {
                    if unsafe { EmptyClipboard() } == 0 {
                        return Err(ClipboardError::Busy);
                    }
                    cleared = true;
                    Ok(())
                },
                ClipboardFormatSnapshot::restore_to_clipboard,
            )
        });
        if cleared {
            for _ in 0..CAPTURE_RESTORE_RETRIES {
                if restored.is_ok() {
                    break;
                }
                let sequence =
                    match owner.settled_sequence_with_attempts(CAPTURE_RESTORE_OPEN_ATTEMPTS) {
                        Ok(sequence) => sequence,
                        Err(ClipboardError::Superseded) => return Ok(None),
                        Err(_) => continue,
                    };
                // The previous attempt already transferred its successful
                // handles. Keep them visible and retry the remaining formats.
                restored =
                    with_open_clipboard_attempts(owner.hwnd, CAPTURE_RESTORE_OPEN_ATTEMPTS, || {
                        retry_capture_restore_if_current(
                            &mut formats,
                            sequence,
                            owner.hwnd as usize as u64,
                            unsafe { GetClipboardOwner() } as usize as u64,
                            unsafe { GetClipboardSequenceNumber() },
                            ClipboardFormatSnapshot::restore_to_clipboard,
                        )
                    });
            }
        }
        if !restored? {
            return Ok(None);
        }
        // Restoration writes all saved formats directly; it does not hand
        // ownership to an OLE data object. Like publication, it can synthesize
        // formats when closed, so the retry token must be settled under owner
        // verification rather than captured inside the preceding write.
        match owner.settled_sequence() {
            Ok(sequence) => Ok(Some(sequence)),
            Err(ClipboardError::Superseded) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn with_read_only_clipboard<T>(
    operation: impl FnOnce() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    with_open_clipboard_owner(ptr::null_mut(), operation)
}

fn with_open_clipboard_owner<T>(
    owner: HWND,
    operation: impl FnOnce() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    with_open_clipboard_attempts(owner, CLIPBOARD_OPEN_ATTEMPTS, operation)
}

fn with_open_clipboard_attempts<T>(
    owner: HWND,
    attempts: usize,
    operation: impl FnOnce() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    for attempt in 1..=attempts {
        if unsafe { OpenClipboard(owner) } != 0 {
            let result = operation();
            unsafe {
                let _ = CloseClipboard();
            }
            return result;
        }
        if attempt < attempts {
            thread::sleep(Duration::from_millis(15));
        }
    }
    Err(ClipboardError::Busy)
}

#[cfg(test)]
mod tests {
    use super::{
        ClipboardError, ClipboardFormatSnapshot, ClipboardPublication, ClipboardReadOutcome,
        ClipboardRenderState, ClipboardSnapshot, GMEM_MOVEABLE, GlobalAlloc,
        acknowledged_read_outcome, begin_clipboard_transaction, claim_copied_text_using,
        clipboard_sequence_still_owned, collect_preservable_formats, is_retryable_capture_error,
        is_transient_read_error, lossless_ansi_bytes, publication_still_owned,
        publish_if_sequence_current, publish_precondition_holds, request_is_from_target,
        restore_preserved_formats_if_current, restore_preserved_formats_if_publication_owned,
    };
    use std::{cell::Cell, time::Duration};

    #[test]
    fn ansi_payload_is_only_available_after_an_exact_round_trip() {
        assert_eq!(
            lossless_ansi_bytes("résumé", 1252).unwrap(),
            Some(b"r\xe9sum\xe9\0".to_vec())
        );
        assert_eq!(lossless_ansi_bytes("Привет ∞", 1252).unwrap(), None);
        assert_eq!(
            lossless_ansi_bytes("Привет 🧪", 65001).unwrap(),
            Some("Привет 🧪\0".as_bytes().to_vec())
        );
    }

    #[test]
    fn finishing_a_publication_disarms_delayed_rendering_without_changing_its_generation() {
        let mut state = ClipboardRenderState {
            accepts_render_requests: true,
            generation: 7,
            payload: "unconfirmed dictation".to_owned(),
            ..Default::default()
        };
        state.retire_payload();
        assert!(!state.accepts_render_requests);
        assert!(state.payload.is_empty());
        assert_eq!(state.generation, 7);
    }

    #[test]
    fn capture_accepts_its_own_post_close_synthesized_sequence() {
        let mut owned = None;
        let result = claim_copied_text_using(
            &|| true,
            Duration::from_millis(1),
            Duration::from_millis(100),
            &mut owned,
            |_| Ok(("owned synthetic selection".to_owned(), 45_196)),
            |_, _, token| {
                // Native Windows regression: SetClipboardData reported 45202,
                // then CloseClipboard synthesized formats and advanced to 45205.
                *token = Some(45_202);
                super::settled_capture_sequence(500, 500, 45_205)
            },
            || 45_205,
        );
        assert_eq!(result, Ok("owned synthetic selection".to_owned()));
        assert_eq!(owned, Some(45_205));
    }

    #[test]
    fn capture_never_adopts_a_foreign_or_unknown_post_close_sequence() {
        for (own_window, observed_owner) in [(500, 600), (500, 0), (0, 0)] {
            let reads = Cell::new(0);
            let mut owned = None;
            let result = claim_copied_text_using(
                &|| true,
                Duration::ZERO,
                Duration::from_millis(100),
                &mut owned,
                |_| {
                    reads.set(reads.get() + 1);
                    Ok(("owned synthetic selection".to_owned(), 41))
                },
                |_, _, token| {
                    *token = Some(42);
                    super::settled_capture_sequence(own_window, observed_owner, 99)
                },
                || 99,
            );
            assert_eq!(result, Err(ClipboardError::Superseded));
            assert_eq!(
                owned, None,
                "a newer or anonymous Copy is not ours to restore"
            );
            assert_eq!(reads.get(), 1, "do not recapture foreign clipboard text");
        }
    }

    #[test]
    fn a_foreign_copy_before_the_first_completed_read_is_never_claimed() {
        let mut read = false;
        let result = super::acquire_target_copy(40, 41, false, || {
            read = true;
            Ok("foreign value")
        });
        assert_eq!(result, Err(ClipboardError::Superseded));
        assert!(!read);
    }

    #[test]
    fn a_target_completing_empty_then_set_before_open_is_still_capturable() {
        let result = super::acquire_target_copy(40, 42, true, || Ok("selected text"));
        assert_eq!(result, Ok("selected text"));
    }
    #[test]
    fn a_proven_target_read_does_not_wait_on_an_optional_uia_provider() {
        let state = ClipboardRenderState {
            rendered: true,
            target_requested: true,
            ..Default::default()
        };
        let mut provider_called = false;
        let result =
            acknowledged_read_outcome(state.any_rendered(), state.target_requested, || {
                provider_called = true;
                false
            });
        assert_eq!(result, Some(ClipboardReadOutcome::TargetRead));
        assert!(
            !provider_called,
            "the target already supplied a consumption acknowledgement"
        );
    }

    #[test]
    fn ui_automation_cannot_verify_paste_before_any_payload_was_rendered() {
        assert_eq!(
            acknowledged_read_outcome(false, false, || {
                panic!("no consumer could receive the clipboard text before rendering")
            }),
            None
        );
    }

    #[test]
    fn anonymous_materialization_requires_either_verification_or_the_full_lease() {
        let state = ClipboardRenderState {
            rendered: true,
            ..Default::default()
        };
        assert_eq!(
            acknowledged_read_outcome(state.any_rendered(), state.target_requested, || false),
            None
        );
        assert_eq!(
            acknowledged_read_outcome(state.any_rendered(), state.target_requested, || true),
            Some(ClipboardReadOutcome::TargetVerified)
        );
    }

    #[test]
    fn capture_and_insert_transactions_cannot_overlap_or_block_the_sta() {
        let first = begin_clipboard_transaction().expect("first transaction");
        let second = std::thread::spawn(|| begin_clipboard_transaction().map(|_| ()))
            .join()
            .expect("contending operation must return immediately");
        drop(first);
        assert_eq!(second, Err(ClipboardError::Busy));
        assert!(begin_clipboard_transaction().is_ok());
    }

    #[test]
    fn failed_privacy_publication_never_claims_a_new_foreign_sequence() {
        let mut owned = None;
        let result = claim_copied_text_using(
            &|| true,
            Duration::ZERO,
            Duration::from_millis(100),
            &mut owned,
            |_| Ok(("selection".to_owned(), 41)),
            |_, _, _| Err(ClipboardError::Busy),
            || 99,
        );
        assert_eq!(result, Ok("selection".to_owned()));
        assert_ne!(owned, Some(99), "a failed writer cannot own a foreign Copy");
    }

    #[test]
    fn a_foreign_copy_before_privacy_publication_aborts_capture() {
        let mut owned = None;
        let result = claim_copied_text_using(
            &|| true,
            Duration::ZERO,
            Duration::from_millis(100),
            &mut owned,
            |_| Ok(("selection".to_owned(), 41)),
            |_, _, _| Err(ClipboardError::Superseded),
            || 99,
        );
        assert_eq!(result, Err(ClipboardError::Superseded));
        assert_eq!(owned, None);
    }

    #[test]
    fn focus_lost_during_read_leaves_the_new_clipboard_data_alone() {
        let focused = Cell::new(true);
        let mut owned = None;
        let result = claim_copied_text_using(
            &|| focused.get(),
            Duration::ZERO,
            Duration::from_millis(100),
            &mut owned,
            |token| {
                focused.set(false);
                *token = Some(41);
                Ok(("copy with uncertain origin".to_owned(), 41))
            },
            |_, _, _| panic!("the changed target must not claim this copy"),
            || 41,
        );
        assert_eq!(result, Err(ClipboardError::TargetChanged));
        assert_eq!(owned, None);
    }

    #[test]
    fn a_new_copy_after_publication_is_never_recaptured_or_restored() {
        let reads = Cell::new(0);
        let mut owned = None;
        let result = claim_copied_text_using(
            &|| true,
            Duration::from_millis(20),
            Duration::from_millis(30),
            &mut owned,
            |_| {
                reads.set(reads.get() + 1);
                Ok(("selection".to_owned(), 41))
            },
            |_, _, _| Ok(42),
            || 99,
        );
        assert_eq!(result, Err(ClipboardError::Superseded));
        assert_eq!(reads.get(), 1);
        assert_eq!(owned, None);
    }

    #[test]
    fn a_user_copy_between_capture_and_publish_prevents_replacement() {
        assert!(publish_precondition_holds(41, 41));
        assert!(!publish_precondition_holds(41, 42));

        let mut destructive_callback_entered = false;
        let result = publish_if_sequence_current(41, 42, || {
            destructive_callback_entered = true;
            Ok(())
        })
        .expect("a foreign Copy is a non-destructive rejection");

        assert_eq!(result, None);
        assert!(!destructive_callback_entered);
    }

    #[test]
    fn own_delayed_materialization_keeps_publication_owned() {
        let publication = ClipboardPublication {
            generation: 7,
            replacement_sequence: 41,
        };

        assert!(publication_still_owned(publication, 7, 42, 100, 100,));

        let mut formats = vec![13];
        let mut clipboard_was_emptied = false;
        let mut cleared_temporary_payload = false;
        let restored = restore_preserved_formats_if_publication_owned(
            &mut formats,
            &mut cleared_temporary_payload,
            publication,
            7,
            42,
            100,
            100,
            || {
                clipboard_was_emptied = true;
                Ok(())
            },
            |_| Ok(()),
        )
        .expect("own materialization remains restorable");

        assert!(restored);
        assert!(clipboard_was_emptied);
    }

    #[test]
    fn a_user_copy_after_materialization_prevents_restore() {
        let publication = ClipboardPublication {
            generation: 7,
            replacement_sequence: 41,
        };

        assert!(!publication_still_owned(publication, 7, 43, 200, 100,));

        let mut formats = vec![13];
        let mut clipboard_was_emptied = false;
        let mut cleared_temporary_payload = false;
        let restored = restore_preserved_formats_if_publication_owned(
            &mut formats,
            &mut cleared_temporary_payload,
            publication,
            7,
            43,
            200,
            100,
            || {
                clipboard_was_emptied = true;
                Ok(())
            },
            |_| Ok(()),
        )
        .expect("a foreign Copy is a safe no-op");

        assert!(!restored);
        assert!(!clipboard_was_emptied);
    }

    #[test]
    fn only_an_unreadable_standard_format_aborts_the_capture() {
        let without = |missing: u32| {
            collect_preservable_formats(
                [13, 49_858, 49_900, 17],
                |format| format == 49_900,
                move |format| Ok((format != missing).then_some(format)),
            )
        };
        assert_eq!(without(49_858), Ok(vec![13, 49_900, 17]));
        assert_eq!(without(49_900), Err(ClipboardError::InvalidData));
        assert_eq!(without(17), Err(ClipboardError::InvalidData));
    }

    #[test]
    fn a_nonempty_clipboard_with_no_readable_formats_is_rejected() {
        let result = collect_preservable_formats([49_858], |_| false, |_| Ok(None::<u32>));

        assert_eq!(result, Err(ClipboardError::InvalidData));
    }

    #[test]
    fn a_duplication_failure_aborts_the_entire_snapshot() {
        let result = collect_preservable_formats(
            [13, 17],
            |_| false,
            |format| {
                if format == 17 {
                    Err(ClipboardError::Allocation)
                } else {
                    Ok(Some(format))
                }
            },
        );

        assert_eq!(result, Err(ClipboardError::Allocation));
    }

    #[test]
    fn all_advertised_readable_formats_restore_together() {
        let mut formats =
            collect_preservable_formats([13, 8], |_| false, |format| Ok(Some(format)))
                .expect("readable standard formats should form a complete snapshot");
        let mut clipboard_was_emptied = false;
        let mut restored = Vec::new();

        let restored_snapshot = restore_preserved_formats_if_current(
            &mut formats,
            41,
            41,
            || {
                clipboard_was_emptied = true;
                Ok(())
            },
            |format| {
                restored.push(*format);
                Ok(())
            },
        )
        .expect("matching clipboard sequence should restore the snapshot");

        assert!(restored_snapshot);
        assert!(clipboard_was_emptied);
        assert_eq!(restored, vec![13, 8]);
    }

    #[test]
    fn a_failed_format_does_not_prevent_later_formats_from_being_restored() {
        let mut formats = [13, 49_858, 17];
        let mut restored = Vec::new();

        let result = restore_preserved_formats_if_current(
            &mut formats,
            41,
            41,
            || Ok(()),
            |format| {
                if *format == 49_858 {
                    return Err(ClipboardError::Allocation);
                }
                restored.push(*format);
                Ok(())
            },
        );

        assert_eq!(result, Err(ClipboardError::Allocation));
        assert_eq!(restored, [13, 17]);
    }

    #[test]
    fn capture_restore_retries_only_the_missing_format_while_owner_and_sequence_match() {
        let mut pending = [Some(13), Some(8), Some(17)];
        let mut writes = Vec::new();
        let mut empty_calls = 0;
        let mut fail_image_once = true;
        let mut write_format = |slot: &mut Option<u32>| {
            if let Some(format) = *slot {
                writes.push(format);
                if format == 8 && std::mem::take(&mut fail_image_once) {
                    return Err(ClipboardError::Allocation);
                }
                *slot = None;
            }
            Ok(())
        };

        assert_eq!(
            restore_preserved_formats_if_current(
                &mut pending,
                41,
                41,
                || {
                    empty_calls += 1;
                    Ok(())
                },
                &mut write_format,
            ),
            Err(ClipboardError::Allocation)
        );
        assert_eq!(pending, [None, Some(8), None]);

        for (observed_owner, sequence) in [(7, 43), (9, 42)] {
            assert_eq!(
                super::retry_capture_restore_if_current(
                    &mut pending,
                    42,
                    7,
                    observed_owner,
                    sequence,
                    &mut write_format,
                ),
                Ok(false)
            );
        }
        assert_eq!(
            super::retry_capture_restore_if_current(&mut pending, 42, 7, 7, 42, write_format),
            Ok(true)
        );
        assert_eq!(pending, [None, None, None]);
        assert_eq!(writes, [13, 8, 17, 8]);
        assert_eq!(empty_calls, 1);
    }

    #[test]
    fn a_newer_user_copy_wins_without_emptying_the_clipboard() {
        let mut formats = vec![13, 8];
        let mut clipboard_was_emptied = false;
        let mut restored = Vec::new();

        let restored_snapshot = restore_preserved_formats_if_current(
            &mut formats,
            41,
            42,
            || {
                clipboard_was_emptied = true;
                Ok(())
            },
            |format| {
                restored.push(*format);
                Ok(())
            },
        )
        .expect("a superseded clipboard is a safe no-op");

        assert!(!restored_snapshot);
        assert!(!clipboard_was_emptied);
        assert!(restored.is_empty());
    }

    #[test]
    fn restore_is_rejected_when_sequence_changes_while_clipboard_open_retries() {
        let sequence_before_open = 41;
        let sequence_after_retry = 42;

        assert!(!clipboard_sequence_still_owned(
            sequence_before_open,
            sequence_after_retry
        ));
    }

    #[test]
    fn delayed_rendering_errors_are_retryable() {
        assert!(is_transient_read_error(&ClipboardError::Busy));
        assert!(is_transient_read_error(&ClipboardError::NoText));
        assert!(is_transient_read_error(&ClipboardError::InvalidData));
        assert!(!is_transient_read_error(&ClipboardError::TargetChanged));
        assert!(!is_transient_read_error(&ClipboardError::CopyTimeout));
    }

    #[test]
    fn failed_direct_copy_can_escalate_to_the_application_shortcut() {
        assert!(is_retryable_capture_error(&ClipboardError::Busy));
        assert!(is_retryable_capture_error(&ClipboardError::NoText));
        assert!(is_retryable_capture_error(&ClipboardError::CopyTimeout));
        assert!(is_retryable_capture_error(&ClipboardError::InvalidData));
        assert!(!is_retryable_capture_error(&ClipboardError::TargetChanged));
    }

    #[test]
    fn anonymous_clipboard_read_is_not_delivery_acknowledgement() {
        assert!(!request_is_from_target(0, 42, 0, 100));
        assert!(request_is_from_target(42, 42, 0, 100));
        assert!(request_is_from_target(7, 42, 100, 100));
        assert!(!request_is_from_target(7, 42, 200, 100));
    }

    #[test]
    fn only_a_reader_in_the_target_window_can_acknowledge_the_payload() {
        use super::{RenderRequest, classify_render_request};
        let target = rust_protocol::TargetSnapshot {
            process_id: 42,
            window_handle: 100,
            ..Default::default()
        };
        assert_eq!(
            classify_render_request(42, 100, target),
            RenderRequest::TargetWindow
        );
        assert_eq!(
            classify_render_request(7, 100, target),
            RenderRequest::TargetWindow,
            "a legitimate cross-process child shares the destination's root"
        );
        assert_eq!(
            classify_render_request(0, 0, target),
            RenderRequest::Compatible
        );
        assert_eq!(
            classify_render_request(42, 200, target),
            RenderRequest::Compatible
        );
        assert_eq!(
            classify_render_request(7, 200, target),
            RenderRequest::Foreign
        );
    }

    #[test]
    fn a_partial_restore_retries_only_the_unsent_formats_without_emptying_again() {
        let publication = ClipboardPublication {
            generation: 7,
            replacement_sequence: 41,
        };
        let mut formats = [Some(13), Some(49_858), Some(17)];
        let mut cleared_temporary_payload = false;
        let mut clears = 0;
        let mut transfers = Vec::new();

        for retry in [false, true] {
            let result = restore_preserved_formats_if_publication_owned(
                &mut formats,
                &mut cleared_temporary_payload,
                publication,
                7,
                42,
                100,
                100,
                || {
                    clears += 1;
                    Ok(())
                },
                |format| {
                    let Some(id) = *format else {
                        return Ok(());
                    };
                    if id == 49_858 && !retry {
                        return Err(ClipboardError::Allocation);
                    }
                    transfers.push(id);
                    *format = None;
                    Ok(())
                },
            );
            if retry {
                assert_eq!(result, Ok(true));
            } else {
                assert_eq!(result, Err(ClipboardError::Allocation));
            }
        }

        assert!(cleared_temporary_payload);
        assert_eq!(clears, 1);
        assert_eq!(transfers, [13, 17, 49_858]);
        assert_eq!(formats, [None; 3]);
    }

    #[test]
    fn a_snapshot_can_prepare_two_independent_restores() {
        let original = unsafe { GlobalAlloc(GMEM_MOVEABLE, 32) };
        assert!(!original.is_null());
        let snapshot = ClipboardSnapshot {
            formats: vec![ClipboardFormatSnapshot {
                format: 13,
                handle: original,
            }],
        };

        let first = snapshot.prepare_restore().expect("first restore copy");
        let second = snapshot.prepare_restore().expect("second restore copy");

        assert_eq!(snapshot.formats[0].handle, original);
        assert_ne!(first[0].handle, original);
        assert_ne!(second[0].handle, original);
        assert_ne!(first[0].handle, second[0].handle);
    }
}

#[cfg(test)]
mod settled_disposition_tests {
    use super::{
        ClipboardError, ClipboardPasteDisposition, ClipboardReadOutcome, await_paste_read,
        settled_disposition,
    };

    #[test]
    fn a_partial_paste_waits_for_a_target_read_without_announcing_dispatch() {
        let outcome = await_paste_read(
            Err(ClipboardError::DeliveryUnconfirmed),
            &mut || panic!("partial shortcut must not announce dispatch"),
            || Ok(ClipboardReadOutcome::TargetRead),
        );
        assert_eq!(outcome, Ok(ClipboardReadOutcome::TargetRead));
    }

    #[test]
    fn a_partial_paste_with_only_an_anonymous_read_stays_unconfirmed() {
        let outcome = await_paste_read(
            Err(ClipboardError::DeliveryUnconfirmed),
            &mut || panic!("partial shortcut must not announce dispatch"),
            || Ok(ClipboardReadOutcome::DispatchedUnverified),
        );
        assert_eq!(outcome, Err(ClipboardError::DeliveryUnconfirmed));
    }

    #[test]
    fn the_previous_clipboard_returns_only_after_the_target_has_read_the_dictation() {
        use super::previous_contents_may_return;
        let may_return =
            |outcome, answers: bool| previous_contents_may_return(&outcome, || answers);
        for answers in [false, true] {
            assert!(may_return(
                Ok(ClipboardReadOutcome::TargetVerified),
                answers
            ));
            assert!(may_return(Ok(ClipboardReadOutcome::TargetRead), answers));
            // The shortcut is on its way, and nothing shows that it was handled.
            // On 2026-12-26 Edge read the dictation at once, its page was busy
            // for four seconds, and the page then pasted the restored contents.
            assert!(!may_return(
                Ok(ClipboardReadOutcome::ReadByUnknown),
                answers
            ));
            assert!(!may_return(Ok(ClipboardReadOutcome::NoRead), answers));
            assert!(!may_return(
                Err(ClipboardError::DeliveryUnconfirmed),
                answers
            ));
            // No key was sent, so no paste can come late.
            assert!(may_return(Err(ClipboardError::Superseded), answers));
            assert!(may_return(Err(ClipboardError::Paste), answers));
        }
        assert!(may_return(
            Ok(ClipboardReadOutcome::DispatchedUnverified),
            true
        ));
        assert!(!may_return(
            Ok(ClipboardReadOutcome::DispatchedUnverified),
            false
        ));
    }

    #[test]
    fn a_rejected_paste_does_not_wait_for_a_read() {
        let outcome = await_paste_read(
            Err(ClipboardError::Paste),
            &mut || panic!("rejected shortcut must not announce dispatch"),
            || panic!("rejected shortcut must not wait for acknowledgement"),
        );
        assert_eq!(outcome, Err(ClipboardError::Paste));
    }

    #[test]
    fn an_unverified_dispatched_paste_is_not_reported_as_not_delivered_on_restore_failure() {
        let result = settled_disposition(
            ClipboardReadOutcome::DispatchedUnverified,
            Err(ClipboardError::Busy),
        );
        assert_eq!(result, Err(ClipboardError::DeliveryUnconfirmed));
    }

    #[test]
    fn a_restore_failure_after_a_verified_paste_is_still_delivered() {
        assert!(matches!(
            settled_disposition(
                ClipboardReadOutcome::TargetVerified,
                Err(ClipboardError::Busy)
            ),
            Ok(ClipboardPasteDisposition::VerifiedRestoreFailed)
        ));
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::TargetRead, Err(ClipboardError::Busy)),
            Ok(ClipboardPasteDisposition::PayloadReadRestoreFailed)
        ));
    }

    #[test]
    fn the_other_outcomes_keep_their_meaning() {
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::TargetVerified, Ok(true)),
            Ok(ClipboardPasteDisposition::VerifiedAndRestored)
        ));
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::TargetRead, Ok(false)),
            Ok(ClipboardPasteDisposition::PayloadReadAndSuperseded)
        ));
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::ReadByUnknown, Ok(false)),
            Ok(ClipboardPasteDisposition::DispatchedUnverifiedAndKept)
        ));
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::DispatchedUnverified, Ok(false)),
            Err(ClipboardError::DeliveryUnconfirmed)
        ));
        assert!(matches!(
            settled_disposition(ClipboardReadOutcome::NoRead, Ok(true)),
            Err(ClipboardError::DeliveryUnconfirmed)
        ));
    }
}
