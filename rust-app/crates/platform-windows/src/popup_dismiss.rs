use std::{
    collections::HashMap,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GA_ROOT, GetAncestor, GetMessageW, GetWindowRect,
            HHOOK, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
            PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
            WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEWHEEL,
            WM_QUIT, WM_RBUTTONDOWN, WindowFromPoint,
        },
    },
};

static ACTIVE_POPUPS: OnceLock<Mutex<HashMap<usize, bool>>> = OnceLock::new();
/// The hook thread, told to install or remove the hook as popups come and go.
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// Sent to the hook thread after the set of popups changed.
const WM_SYNC_HOOK: u32 = WM_APP + 0x51;
static PIN_CLICK_CAPTURED: AtomicUsize = AtomicUsize::new(0);
static DISMISS_SENDER: OnceLock<mpsc::Sender<DismissSignal>> = OnceLock::new();
static PIN_AREAS: Mutex<Vec<(usize, PinArea)>> = Mutex::new(Vec::new());

/// Where a card draws its pin button, in logical pixels from the top right
/// corner of the window. Its width follows the word in the interface language.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinArea {
    pub right: f32,
    pub top: f32,
    pub width: f32,
}

impl PinArea {
    const HEIGHT: f32 = 24.0;
    /// A card that has not said anything yet has the shortest button.
    const DEFAULT: Self = Self {
        right: 8.0,
        top: 7.0,
        width: 44.0,
    };

    fn contains(self, window: &RECT, scale: f32, point: POINT) -> bool {
        let scaled = |length: f32| (length * scale).round() as i32;
        let right = window.right - scaled(self.right);
        let top = window.top + scaled(self.top);
        (window.right - scaled(self.right + self.width)..right).contains(&point.x)
            && (top..window.top + scaled(self.top + Self::HEIGHT)).contains(&point.y)
    }
}

enum DismissSignal {
    Dismiss(u64),
    PinChanged(u64, bool),
    Scroll(u64, i32),
    Shutdown,
}

pub struct PopupDismissMonitor {
    thread_id: u32,
    hook_thread: Option<thread::JoinHandle<()>>,
    event_thread: Option<thread::JoinHandle<()>>,
}

impl PopupDismissMonitor {
    pub fn start(
        on_dismiss: impl Fn(u64) + Send + 'static,
        on_pin_changed: impl Fn(u64, bool) + Send + 'static,
        on_scroll: impl Fn(u64, i32) + Send + 'static,
    ) -> Result<Self, String> {
        let (dismiss_sender, dismiss_receiver) = mpsc::channel();
        DISMISS_SENDER
            .set(dismiss_sender)
            .map_err(|_| "popup dismiss monitor was already initialized".to_owned())?;

        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let hook_thread = thread::Builder::new()
            .name("translation-popup-mouse-hook".to_owned())
            .spawn(move || run_mouse_hook(ready_sender))
            .map_err(|error| error.to_string())?;
        let thread_id = match ready_receiver.recv() {
            Ok(Ok(thread_id)) => thread_id,
            Ok(Err(error)) => {
                let _ = hook_thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = hook_thread.join();
                return Err("popup mouse hook stopped during startup".to_owned());
            }
        };
        let event_thread = match thread::Builder::new()
            .name("translation-popup-dismiss-events".to_owned())
            .spawn(move || {
                while let Ok(signal) = dismiss_receiver.recv() {
                    match signal {
                        DismissSignal::Dismiss(window_handle) => on_dismiss(window_handle),
                        DismissSignal::PinChanged(window_handle, pinned) => {
                            on_pin_changed(window_handle, pinned)
                        }
                        DismissSignal::Scroll(window_handle, delta) => {
                            on_scroll(window_handle, delta)
                        }
                        DismissSignal::Shutdown => break,
                    }
                }
            }) {
            Ok(thread) => thread,
            Err(error) => {
                // SAFETY: thread_id belongs to hook_thread, whose message queue
                // was created before the ready notification.
                unsafe {
                    let _ = PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
                }
                let _ = hook_thread.join();
                return Err(error.to_string());
            }
        };

        Ok(Self {
            thread_id,
            hook_thread: Some(hook_thread),
            event_thread: Some(event_thread),
        })
    }
}

impl Drop for PopupDismissMonitor {
    fn drop(&mut self) {
        deactivate_all_popup_dismiss();
        // SAFETY: thread_id belongs to the hook thread created by start().
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(thread) = self.hook_thread.take() {
            let _ = thread.join();
        }
        let _ = DISMISS_SENDER
            .get()
            .map(|sender| sender.send(DismissSignal::Shutdown));
        if let Some(thread) = self.event_thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn activate_popup_dismiss(window_handle: u64) {
    let window_handle = window_handle as usize;
    popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(window_handle)
        .or_insert(false);
    request_hook_sync();
}

/// The global mouse hook exists only while a translation popup is open. It
/// used to stay installed for the whole session, so every mouse event in
/// Windows passed through SayFlex even with nothing to dismiss.
fn request_hook_sync() {
    let thread_id = HOOK_THREAD_ID.load(Ordering::Acquire);
    if thread_id != 0 {
        // SAFETY: posting a value-only message to the hook thread's queue.
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_SYNC_HOOK, 0, 0);
        }
    }
}

pub fn set_popup_pinned(window_handle: u64, pinned: bool) {
    popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(window_handle as usize, pinned);
}

pub fn set_popup_pin_area(window_handle: u64, area: PinArea) {
    let window_handle = window_handle as usize;
    let mut areas = PIN_AREAS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    areas.retain(|(handle, _)| *handle != window_handle);
    areas.push((window_handle, area));
}

pub fn deactivate_popup_dismiss(window_handle: u64) {
    let window_handle = window_handle as usize;
    popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&window_handle);
    PIN_AREAS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|(handle, _)| *handle != window_handle);
    let _ =
        PIN_CLICK_CAPTURED.compare_exchange(window_handle, 0, Ordering::AcqRel, Ordering::Acquire);
    request_hook_sync();
}

pub fn deactivate_all_popup_dismiss() {
    popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    PIN_AREAS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    PIN_CLICK_CAPTURED.store(0, Ordering::Release);
    request_hook_sync();
}

fn popup_registry() -> &'static Mutex<HashMap<usize, bool>> {
    ACTIVE_POPUPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn run_mouse_hook(ready: mpsc::SyncSender<Result<u32, String>>) {
    let mut queue_probe = MSG::default();
    // SAFETY: queue_probe is initialized and this call only creates the thread's
    // message queue before another thread may post WM_QUIT.
    unsafe {
        let _ = PeekMessageW(&mut queue_probe, ptr::null_mut(), 0, 0, PM_NOREMOVE);
    }
    // SAFETY: this is the identifier of the current hook thread.
    let thread_id = unsafe { GetCurrentThreadId() };
    HOOK_THREAD_ID.store(thread_id, Ordering::Release);
    if ready.send(Ok(thread_id)).is_err() {
        HOOK_THREAD_ID.store(0, Ordering::Release);
        return;
    }

    let mut hook: Option<MouseHookGuard> = None;
    // A popup may have opened before this thread published its identifier.
    sync_hook(&mut hook);
    let mut message = MSG::default();
    loop {
        // SAFETY: message points to valid storage for the duration of the call.
        let result = unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        if message.hwnd.is_null() && message.message == WM_SYNC_HOOK {
            sync_hook(&mut hook);
            continue;
        }
        // SAFETY: message was produced by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    HOOK_THREAD_ID.store(0, Ordering::Release);
}

/// Installs the hook while any popup is registered and removes it otherwise.
/// Runs on the hook thread, which owns the hook and its message loop.
fn sync_hook(hook: &mut Option<MouseHookGuard>) {
    let wanted = !popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_empty();
    match (wanted, hook.is_some()) {
        (true, false) => {
            // SAFETY: null asks Windows for the current executable module.
            let module = unsafe { GetModuleHandleW(ptr::null()) };
            // SAFETY: mouse_hook has the required ABI and remains valid for
            // the process.
            let handle = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0) };
            if handle.is_null() {
                eprintln!(
                    "translation popup mouse hook could not be installed: {}",
                    std::io::Error::last_os_error()
                );
            } else {
                *hook = Some(MouseHookGuard(handle));
            }
        }
        (false, true) => *hook = None,
        _ => {}
    }
}

unsafe extern "system" fn mouse_hook(code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if code >= 0 {
        let popups = popup_snapshot();
        if !popups.is_empty() {
            // SAFETY: Windows supplies an MSLLHOOKSTRUCT pointer for WH_MOUSE_LL.
            let event = unsafe { &*(l_param as *const MSLLHOOKSTRUCT) };
            let message = w_param as u32;
            if event.flags & LLMHF_INJECTED == 0
                && message == WM_LBUTTONDOWN
                && let Some((window_handle, pinned)) = popups
                    .iter()
                    .copied()
                    .find(|(window_handle, _)| point_is_in_pin(*window_handle, event.pt))
            {
                let pinned = !pinned;
                set_popup_pinned(window_handle as u64, pinned);
                PIN_CLICK_CAPTURED.store(window_handle, Ordering::Release);
                let _ = DISMISS_SENDER.get().map(|sender| {
                    sender.send(DismissSignal::PinChanged(window_handle as u64, pinned))
                });
                return 1;
            }
            if message == WM_LBUTTONUP && PIN_CLICK_CAPTURED.swap(0, Ordering::AcqRel) != 0 {
                return 1;
            }
            if event.flags & LLMHF_INJECTED == 0
                && message == WM_MOUSEWHEEL
                && let Some(window_handle) = popup_at_point(&popups, event.pt)
            {
                let delta = (event.mouseData >> 16) as u16 as i16 as i32;
                let _ = DISMISS_SENDER
                    .get()
                    .map(|sender| sender.send(DismissSignal::Scroll(window_handle as u64, delta)));
                // The preview owns this gesture. Do not scroll the editor
                // beneath the non-activating popup at the same time.
                return 1;
            }
            if event.flags & LLMHF_INJECTED == 0
                && matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
            {
                let dismissed = popups
                    .iter()
                    .filter_map(|(window_handle, pinned)| {
                        (!*pinned && point_is_outside(*window_handle, event.pt))
                            .then_some(*window_handle)
                    })
                    .collect::<Vec<_>>();
                for window_handle in dismissed {
                    deactivate_popup_dismiss(window_handle as u64);
                    let _ = DISMISS_SENDER
                        .get()
                        .map(|sender| sender.send(DismissSignal::Dismiss(window_handle as u64)));
                }
            }
        }
    }
    // SAFETY: forwarding preserves the global mouse hook chain.
    unsafe { CallNextHookEx(ptr::null_mut(), code, w_param, l_param) }
}

fn popup_snapshot() -> Vec<(usize, bool)> {
    popup_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .map(|(window_handle, pinned)| (*window_handle, *pinned))
        .collect()
}

fn popup_at_point(popups: &[(usize, bool)], point: POINT) -> Option<usize> {
    // SAFETY: WindowFromPoint accepts screen coordinates. GetAncestor turns a
    // Slint child surface into the top-level HWND registered by the presenter.
    let root = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) } as usize;
    if root != 0
        && popups
            .iter()
            .any(|(window_handle, _)| *window_handle == root)
    {
        return Some(root);
    }
    popups.iter().find_map(|(window_handle, _)| {
        (!point_is_outside(*window_handle, point)).then_some(*window_handle)
    })
}

fn point_is_in_pin(window_handle: usize, point: POINT) -> bool {
    let mut rect = RECT::default();
    let hwnd = window_handle as *mut core::ffi::c_void;
    // SAFETY: hwnd is the live popup HWND and rect is initialized storage.
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return false;
    }
    // Slint lays the button out in logical pixels. Convert the exact hitbox to
    // physical pixels so the native path remains correct on scaled monitors.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let scale = dpi as f32 / 96.0;
    PIN_AREAS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(handle, _)| *handle == window_handle)
        .map_or(PinArea::DEFAULT, |(_, area)| *area)
        .contains(&rect, scale, point)
}

fn point_is_outside(window_handle: usize, point: POINT) -> bool {
    let mut rect = RECT::default();
    // SAFETY: window_handle is an HWND supplied by the Slint/winit window and
    // rect is valid writable storage.
    if unsafe { GetWindowRect(window_handle as *mut core::ffi::c_void, &mut rect) } == 0 {
        return false;
    }
    point.x < rect.left || point.x >= rect.right || point.y < rect.top || point.y >= rect.bottom
}

struct MouseHookGuard(HHOOK);

impl Drop for MouseHookGuard {
    fn drop(&mut self) {
        // SAFETY: the hook belongs to this guard and is removed exactly once.
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        activate_popup_dismiss, deactivate_all_popup_dismiss, popup_snapshot, set_popup_pinned,
    };

    /// These tests use the process-wide popup registry.
    static REGISTRY: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_hook_follows_the_popups() {
        let _registry = REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut hook = None;
        deactivate_all_popup_dismiss();
        super::sync_hook(&mut hook);
        assert!(hook.is_none(), "no popup, no hook");
        activate_popup_dismiss(91);
        super::sync_hook(&mut hook);
        assert!(hook.is_some(), "an open popup installs the hook");
        super::deactivate_popup_dismiss(91);
        super::sync_hook(&mut hook);
        assert!(hook.is_none(), "the last popup removes it");
    }

    #[test]
    fn a_click_pins_only_where_the_card_draws_the_button() {
        use super::{PinArea, RECT};

        let window = RECT {
            left: 100,
            top: 200,
            right: 604,
            bottom: 500,
        };
        let point = |x, y| super::POINT { x, y };
        // Twice the size, a long word, and an original above the card.
        let area = PinArea {
            right: 13.0,
            top: 80.0,
            width: 66.0,
        };
        for (x, y, inside) in [
            (446, 360, true),
            (577, 407, true),
            (445, 380, false),
            (578, 380, false),
            (500, 359, false),
            (500, 408, false),
            (560, 230, false),
        ] {
            assert_eq!(area.contains(&window, 2.0, point(x, y)), inside, "{x} {y}");
        }
        assert!(PinArea::DEFAULT.contains(&window, 1.0, point(552, 207)));
        assert!(!PinArea::DEFAULT.contains(&window, 1.0, point(551, 207)));
        // A card that cannot be pinned yet has a button of no width.
        let none = PinArea { width: 0.0, ..area };
        assert!(!none.contains(&window, 2.0, point(577, 380)));
    }

    #[test]
    fn a_closed_popup_leaves_no_pin_area_behind() {
        use super::{PIN_AREAS, PinArea, deactivate_popup_dismiss, set_popup_pin_area};

        let _registry = REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        deactivate_all_popup_dismiss();
        let areas = || PIN_AREAS.lock().unwrap().clone();
        let wide = PinArea {
            width: 66.0,
            ..PinArea::DEFAULT
        };
        // The card says where its button is before it is shown, and again.
        set_popup_pin_area(42, PinArea::DEFAULT);
        activate_popup_dismiss(42);
        set_popup_pin_area(42, wide);
        set_popup_pin_area(77, wide);
        assert_eq!(areas(), [(42, wide), (77, wide)]);
        deactivate_popup_dismiss(42);
        assert_eq!(areas(), [(77, wide)]);
        deactivate_all_popup_dismiss();
        assert!(areas().is_empty());
    }

    #[test]
    fn rendered_refresh_preserves_pin_and_other_popups() {
        let _registry = REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        deactivate_all_popup_dismiss();
        activate_popup_dismiss(42);
        set_popup_pinned(42, true);
        activate_popup_dismiss(42);
        activate_popup_dismiss(77);

        let mut popups = popup_snapshot();
        popups.sort_unstable();
        assert_eq!(popups, vec![(42, true), (77, false)]);
        deactivate_all_popup_dismiss();
    }
}
