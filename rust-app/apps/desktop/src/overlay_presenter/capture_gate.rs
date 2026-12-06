//! UI-thread ownership of overlays while workers sample the desktop.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex},
    thread::ThreadId,
};

use super::{CaptureExcludedOverlay, PresentationState};

#[derive(Default)]
struct Gate {
    jobs: usize,
    restores: HashMap<usize, CaptureExcludedOverlay>,
    reveals: HashMap<usize, Box<dyn FnOnce()>>,
}

thread_local! { static GATE: RefCell<Gate> = RefCell::default(); }

// Each physical job owns exactly one non-cloneable hold. Cancelling a logical
// selection does not release the worker that may still be reading the screen.
pub(crate) struct PhysicalCapture {
    ui_thread: ThreadId,
}

impl PhysicalCapture {
    pub(crate) fn begin() -> Self {
        GATE.with_borrow_mut(|gate| gate.jobs += 1);
        Self {
            ui_thread: std::thread::current().id(),
        }
    }
}

impl Drop for PhysicalCapture {
    fn drop(&mut self) {
        if std::thread::current().id() == self.ui_thread {
            release();
        } else if let Err(error) = slint::invoke_from_event_loop(release) {
            rust_app_core::diagnostics::log_line(&format!(
                "capture exclusion release failed: {error}"
            ));
        }
    }
}

fn release() {
    let pending = GATE.with_borrow_mut(|gate| {
        gate.jobs -= 1;
        (gate.jobs == 0).then(|| {
            (
                std::mem::take(&mut gate.restores),
                std::mem::take(&mut gate.reveals),
            )
        })
    });
    if let Some((restores, reveals)) = pending {
        // Restore an existing predecessor before a newly rendered successor.
        // Native calls and owner callbacks must run outside the gate borrow.
        for surface in restores.into_values() {
            if let Err(error) = surface.restore() {
                rust_app_core::diagnostics::log_line(&format!(
                    "capture exclusion restore failed: {error}"
                ));
            }
        }
        for reveal in reveals.into_values() {
            reveal();
        }
    }
}

pub(super) fn defer_restore(surface: &CaptureExcludedOverlay) -> bool {
    GATE.with_borrow_mut(|gate| {
        if gate.jobs == 0 {
            return false;
        }
        let key = Arc::as_ptr(&surface.presenter.state) as usize;
        gate.restores.insert(key, surface.clone());
        true
    })
}

pub(super) fn defer_reveal(
    state: &Arc<Mutex<PresentationState>>,
    build: impl FnOnce() -> Box<dyn FnOnce()>,
) -> bool {
    GATE.with_borrow_mut(|gate| {
        if gate.jobs == 0 {
            return false;
        }
        gate.reveals.insert(Arc::as_ptr(state) as usize, build());
        true
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        ContentPolicy, OverlayContract, PresentationTicket, reveal_revealable,
        test_utils::attached_presenter,
    };
    use super::PhysicalCapture;

    fn ready(presenter: &super::super::OverlayPresenter) -> PresentationTicket {
        let mut state = presenter.state.lock().unwrap();
        let ticket = state.begin_prepare().unwrap();
        state.content_changed(true);
        state.await_frame(ticket).unwrap();
        state.frame_rendered().unwrap()
    }

    #[test]
    fn overlapping_physical_captures_withhold_native_reveal_until_the_last_job_finishes() {
        i_slint_backend_testing::init_no_event_loop();
        let a = PhysicalCapture::begin();
        let b = PhysicalCapture::begin();
        // This presenter did not exist during the exclusion inventory.
        let presenter = attached_presenter(u64::MAX);
        let ticket = ready(&presenter);
        reveal_revealable(
            &presenter.state,
            "capture_gate_test",
            OverlayContract::Interactive,
            ticket,
            &None,
            &presenter.failed_callback,
            None,
        );
        assert!(presenter.state.lock().unwrap().can_reveal(ticket));
        drop(a); // A completed after cancellation or spawn failure; B is still reading.
        assert!(presenter.state.lock().unwrap().can_reveal(ticket));
        drop(b);
        // A native attempt against this deliberately invalid handle reports its failure.
        assert!(presenter.is_current_failure(ticket));
    }

    #[test]
    fn new_recording_overlay_waits_for_the_physical_capture() {
        i_slint_backend_testing::init_no_event_loop();
        let capture = PhysicalCapture::begin();
        let presenter = attached_presenter(u64::MAX);
        presenter.state.lock().unwrap().policy = ContentPolicy::AlwaysRenderable;
        let ticket = ready(&presenter);
        reveal_revealable(
            &presenter.state,
            "capture_gate_test",
            OverlayContract::ClickThrough,
            ticket,
            &None,
            &presenter.failed_callback,
            None,
        );
        assert!(presenter.state.lock().unwrap().can_reveal(ticket));
        drop(capture);
        assert!(presenter.is_current_failure(ticket));
    }

    #[test]
    fn releasing_capture_does_not_reveal_a_retired_ticket_or_an_obsolete_revision() {
        i_slint_backend_testing::init_no_event_loop();
        let capture = PhysicalCapture::begin();
        let presenter = attached_presenter(u64::MAX);
        let retired = ready(&presenter);
        reveal_revealable(
            &presenter.state,
            "capture_gate_test",
            OverlayContract::Interactive,
            retired,
            &None,
            &presenter.failed_callback,
            None,
        );
        presenter.state.lock().unwrap().retire();
        let active = ready(&presenter);
        reveal_revealable(
            &presenter.state,
            "capture_gate_test",
            OverlayContract::Interactive,
            active,
            &None,
            &presenter.failed_callback,
            None,
        );
        presenter.state.lock().unwrap().content_changed(true);
        drop(capture);
        assert_eq!(presenter.pending_ticket(), Some(active));
        assert!(presenter.current_failure_ticket().is_none());
        assert!(!presenter.state.lock().unwrap().can_reveal(active));
    }

    #[cfg(all(windows, feature = "screen-translation"))]
    #[test]
    fn cancelled_capture_and_later_failed_job_keep_presented_and_pending_hwnds_cloaked() {
        use rust_platform_windows::{
            clear_screen_result_window_mode, conceal_overlay_window,
            configure_screen_result_window, position_screen_result_window_for_region,
            prepare_overlay_frame, reveal_overlay_window, visible_overlay_bounds,
        };
        use std::{ptr::null_mut, sync::mpsc, time::Duration};
        use windows_sys::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP},
        };
        struct OwnedWindow(HWND);
        impl OwnedWindow {
            fn new() -> Self {
                let class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        class.as_ptr(),
                        WS_POPUP,
                        0,
                        0,
                        400,
                        200,
                        null_mut(),
                        null_mut(),
                        null_mut(),
                        null_mut(),
                    )
                };
                assert!(!hwnd.is_null());
                let owned = Self(hwnd);
                let handle = owned.handle();
                configure_screen_result_window(handle, false).unwrap();
                conceal_overlay_window(handle).unwrap();
                position_screen_result_window_for_region(handle, (70, 100, 220, 180)).unwrap();
                prepare_overlay_frame(handle).unwrap();
                owned
            }
            fn handle(&self) -> u64 {
                self.0 as usize as u64
            }
        }
        impl Drop for OwnedWindow {
            fn drop(&mut self) {
                clear_screen_result_window_mode(self.handle());
                unsafe { DestroyWindow(self.0) };
            }
        }
        i_slint_backend_testing::init_no_event_loop();
        let old = OwnedWindow::new();
        let shown = super::super::test_utils::presented_presenter(old.handle());
        reveal_overlay_window(old.handle()).unwrap();
        let before = visible_overlay_bounds(old.handle()).unwrap().unwrap();

        let mut coordinator = crate::screen_translation::ScreenTranslationCoordinator::default();
        let request_id = rust_protocol::RequestId::new();
        coordinator.begin(request_id);
        let reading = PhysicalCapture::begin();
        shown.cloak_for_capture().unwrap().unwrap();
        let (signal, wait) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(10))
                .expect("capture job was released");
            reading
        });
        coordinator.close(request_id);
        assert!(!coordinator.is_selecting(request_id));
        let second = PhysicalCapture::begin();
        let next = OwnedWindow::new();
        let pending = attached_presenter(next.handle());
        let ticket = ready(&pending);
        reveal_revealable(
            &pending.state,
            "capture_gate_test",
            OverlayContract::Interactive,
            ticket,
            &None,
            &pending.failed_callback,
            None,
        );
        drop(second); // capture startup failed; the cancelled physical worker is still live
        assert_eq!(visible_overlay_bounds(old.handle()).unwrap(), None);
        assert_eq!(visible_overlay_bounds(next.handle()).unwrap(), None);
        assert!(!pending.is_current_presentation(ticket));
        signal.send(()).unwrap();
        drop(worker.join().unwrap()); // receipt for the stale physical request arrives on the UI
        assert_eq!(visible_overlay_bounds(old.handle()).unwrap(), Some(before));
        assert!(visible_overlay_bounds(next.handle()).unwrap().is_some());
        assert!(pending.is_current_presentation(ticket));
    }
}
