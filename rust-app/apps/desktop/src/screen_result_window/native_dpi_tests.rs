//! Opt-in Windows test. Uses one owned, inactive result window and synthetic OCR.
//! Run the exact ignored test in a fresh process with two different monitor DPIs.

use std::{
    cell::{Cell, RefCell},
    ptr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use i_slint_backend_testing::ElementHandle;
use rust_platform_windows::{
    region_selection::attached_monitor_regions, screen_capture::RgbaFrame,
};
use rust_protocol::{BlockCompletion, RequestId, ScreenBlockId, SourceContext};
use slint::{
    ComponentHandle, Model, Timer, TimerMode,
    winit_030::winit::platform::windows::WindowAttributesExtWindows,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
        MonitorFromWindow,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            SetWindowPos, WM_DPICHANGED,
        },
    },
};

use super::{
    PhysicalRect, ScreenResultSnapshot, ScreenResultWindowSlot, create_screen_result_window,
    present_screen_result, retire_screen_result,
};
use crate::{RuntimeEvent, UI_EVENT_HANDLER, screen_result::ScreenResultBlockSnapshot};

const SUBCLASS_ID: usize = 1;
const SOURCE_RECT: PhysicalRect = PhysicalRect {
    x: 137,
    y: 63,
    width: 99,
    height: 23,
};

thread_local! {
    static NATIVE_DPI_MESSAGE: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
}

unsafe extern "system" fn observe_dpi_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _reference: usize,
) -> LRESULT {
    if message == WM_DPICHANGED {
        NATIVE_DPI_MESSAGE.with(|record| {
            record.set((record.get().0.saturating_add(1), (wparam & 0xFFFF) as u32));
        });
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

struct NativeDpiObserver(HWND);

impl NativeDpiObserver {
    fn attach(hwnd: HWND) -> Result<Self, String> {
        NATIVE_DPI_MESSAGE.with(|record| record.set((0, 0)));
        // Only install on our UI thread's owned result HWND.
        if unsafe { SetWindowSubclass(hwnd, Some(observe_dpi_message), SUBCLASS_ID, 0) } == 0 {
            return Err("could not attach the DPI message observer".into());
        }
        Ok(Self(hwnd))
    }
}

impl Drop for NativeDpiObserver {
    fn drop(&mut self) {
        unsafe { RemoveWindowSubclass(self.0, Some(observe_dpi_message), SUBCLASS_ID) };
    }
}

#[derive(Clone, Copy)]
struct Destination {
    monitor: HMONITOR,
    dpi: u32,
    work: RECT,
}

fn destinations() -> Result<Vec<Destination>, String> {
    let mut destinations = Vec::new();
    for region in attached_monitor_regions()? {
        let point = POINT {
            x: region.bounds.x + (region.bounds.width / 2) as i32,
            y: region.bounds.y + (region.bounds.height / 2) as i32,
        };
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (mut dpi, mut dpi_y) = (0, 0);
        if monitor.is_null()
            || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0
            || unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) } != 0
            || dpi == 0
        {
            return Err("could not measure the DPI and work area of an active display".into());
        }
        destinations.push(Destination {
            monitor,
            dpi,
            work: info.rcWork,
        });
    }
    destinations.sort_unstable_by_key(|target| target.dpi);
    destinations.dedup_by_key(|target| target.dpi);
    if destinations.len() < 2 {
        return Err("requires two active monitors with different effective DPI values".into());
    }
    destinations.push(destinations[0]);
    Ok(destinations)
}

fn synthetic_snapshot(anchor: Destination) -> Result<ScreenResultSnapshot, String> {
    let crop_rect = PhysicalRect {
        x: anchor.work.left + 48,
        y: anchor.work.top + 48,
        width: 451,
        height: 321,
    };
    let stride = crop_rect.width * 4;
    let crop = RgbaFrame::try_new(
        crop_rect,
        stride,
        vec![255; (stride * crop_rect.height) as usize],
    )
    .map_err(|error| error.to_string())?;
    let request_id = RequestId::new();
    Ok(ScreenResultSnapshot {
        source_uncertain: false,
        route_capabilities: None,
        unavailable_provider: None,
        request_id,
        capture_id: request_id,
        revision: 1,
        crop: Some(Arc::new(crop)),
        crop_rect,
        blocks: vec![ScreenResultBlockSnapshot {
            ocr_readings_disagree: false,
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("synthetic-caption"),
            source: "Synthetic caption".into(),
            translation: "Synthetic caption".into(),
            completion: BlockCompletion::Completed,
            failure_message: None,
            bounds: SOURCE_RECT,
            fragments: vec![SOURCE_RECT],
            confidence_milli: 1000,
        }],
        context: SourceContext::default(),
        created_unix_ms: 1,
        expires_unix_ms: u64::MAX,
    })
}

fn check_result(
    slot: &ScreenResultWindowSlot,
    crop: PhysicalRect,
    target: Destination,
) -> Result<(), String> {
    let scale = target.dpi as f32 / 96.0;
    let canvas =
        ElementHandle::find_by_element_id(&*slot.window, "ScreenImageResult::image-content")
            .next()
            .ok_or("the Slint result canvas is missing")?
            .size();
    let row = slot
        .window
        .get_screen_blocks()
        .row_data(0)
        .ok_or("OCR hit area is missing")?;
    let actual = [
        canvas.width,
        canvas.height,
        row.source_x,
        row.source_y,
        row.source_width,
        row.source_height,
    ]
    .map(|value| value * scale);
    let expected = [
        crop.width as f32,
        crop.height as f32,
        SOURCE_RECT.x as f32,
        SOURCE_RECT.y as f32,
        SOURCE_RECT.width as f32,
        SOURCE_RECT.height as f32,
    ];
    if actual
        .into_iter()
        .zip(expected)
        .any(|(actual, expected)| (actual - expected).abs() > 0.05)
    {
        return Err(format!(
            "DPI {} canvas/source bounds {actual:?}, expected {expected:?}",
            target.dpi
        ));
    }
    let hwnd = slot.handle() as HWND;
    let mut window = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut window) } == 0
        || window.left < target.work.left
        || window.top < target.work.top
        || window.right > target.work.right
        || window.bottom > target.work.bottom
    {
        return Err(format!(
            "DPI {} window is outside the target work area",
            target.dpi
        ));
    }
    eprintln!(
        "dpi={} hwnd={} window=({},{} {}x{}) canvas/source={actual:?}",
        target.dpi,
        slot.handle(),
        window.left,
        window.top,
        window.right - window.left,
        window.bottom - window.top,
    );
    Ok(())
}

#[test]
#[ignore = "requires an interactive Windows desktop with monitors at different real DPI values"]
fn native_screen_result_reflows_after_real_monitor_dpi_changes() -> Result<(), String> {
    if std::env::var_os("SLINT_SCALE_FACTOR").is_some() {
        return Err("unset SLINT_SCALE_FACTOR to test the actual monitor DPI".into());
    }
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|attributes| {
            attributes.with_active(false).with_skip_taskbar(true)
        })
        .select()
        .map_err(|error| error.to_string())?;
    let targets = destinations()?;
    let snapshot = Rc::new(synthetic_snapshot(targets[0])?);
    let slot = create_screen_result_window(snapshot.request_id, None)?;
    slot.apply_snapshot(&snapshot)?;

    let result = Rc::new(RefCell::new(None));
    let finish = {
        let result = Rc::clone(&result);
        Rc::new(move |outcome| {
            let mut result = result.borrow_mut();
            if result.is_none() {
                *result = Some(outcome);
                let _ = slint::quit_event_loop();
            }
        })
    };
    let reflows = Rc::new(Cell::new(0_u32));
    UI_EVENT_HANDLER.with(|handler| {
        let (slot, snapshot, reflows, finish) = (
            slot.clone(),
            Rc::clone(&snapshot),
            Rc::clone(&reflows),
            Rc::clone(&finish),
        );
        *handler.borrow_mut() = Some(Box::new(move |event| match event {
            RuntimeEvent::ScreenResultDpiChanged { window_handle }
                if window_handle == slot.handle() =>
            {
                if let Err(error) = slot.apply_snapshot(&snapshot) {
                    finish(Err(error));
                }
                reflows.set(reflows.get() + 1);
            }
            RuntimeEvent::ScreenResultPresentationFailed { error, .. } => finish(Err(error)),
            _ => {}
        }));
    });

    let observer = Rc::new(RefCell::new(None));
    let timer = Timer::default();
    let deadline = Instant::now() + Duration::from_secs(10);
    let probe = {
        let (slot, observer, finish) = (slot.clone(), Rc::clone(&observer), Rc::clone(&finish));
        let index = Cell::new(0);
        let before_move = Cell::new((0, 0));
        let crop = snapshot.crop_rect;
        move || -> Result<(), String> {
            let step = index.get();
            let target = targets[step];
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for native result at DPI {}",
                    target.dpi
                ));
            }
            if !slot.is_presented() {
                return Ok(());
            }
            let hwnd = slot.handle() as HWND;
            if unsafe { GetForegroundWindow() } == hwnd {
                return Err("the result window took foreground focus".into());
            }
            let (native_count, native_dpi) = NATIVE_DPI_MESSAGE.with(Cell::get);
            let (previous_native, previous_reflow) = before_move.get();
            if unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) } != target.monitor
                || unsafe { GetDpiForWindow(hwnd) } != target.dpi
                || (slot.window.window().scale_factor() - target.dpi as f32 / 96.0).abs() > 0.001
                || step > 0
                    && (native_count <= previous_native
                        || native_dpi != target.dpi
                        || reflows.get() <= previous_reflow)
            {
                return Ok(());
            }
            check_result(&slot, crop, target)?;
            if step == 0 {
                *observer.borrow_mut() = Some(NativeDpiObserver::attach(hwnd)?);
            }
            let Some(next) = targets.get(step + 1) else {
                finish(Ok(()));
                return Ok(());
            };
            before_move.set((native_count, reflows.get()));
            index.set(step + 1);
            // Move only the owned HWND. Let Windows and Winit process the genuine DPI change.
            if unsafe {
                SetWindowPos(
                    hwnd,
                    ptr::null_mut(),
                    next.work.left + 48,
                    next.work.top + 48,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                )
            } == 0
            {
                return Err("could not move the owned result window".into());
            }
            Ok(())
        }
    };
    let measured = (|| {
        present_screen_result(&slot, snapshot.crop_rect)?;
        timer.start(TimerMode::Repeated, Duration::from_millis(30), move || {
            if let Err(error) = probe() {
                finish(Err(error));
            }
        });
        slint::run_event_loop().map_err(|error| error.to_string())?;
        result
            .borrow_mut()
            .take()
            .ok_or("the native DPI test produced no result")?
    })();
    timer.stop();
    observer.borrow_mut().take();
    UI_EVENT_HANDLER.with(|handler| {
        handler.borrow_mut().take();
    });
    retire_screen_result(&slot, "native_dpi_test");
    measured
}
