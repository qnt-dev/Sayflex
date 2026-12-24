use rust_platform_windows::visible_overlay_bounds;
use slint::{ComponentHandle, Model, PhysicalPosition, PhysicalSize};

use crate::{
    RuntimeUi, reflow_screen_result_view,
    screen_result_window::{ScreenResultWindowSlot, pin_screen_result},
};

pub(super) struct RetryView {
    handle: u64,
    bounds: [i32; 4],
    selection: String,
    scroll: (f32, f32),
}

impl RetryView {
    pub(super) fn configure(
        slot: &ScreenResultWindowSlot,
        runtime: &RuntimeUi,
    ) -> Result<(), String> {
        pin_screen_result(slot, true)?;
        reflow_screen_result_view(slot.handle(), Some(2), runtime);
        slot.window.set_screen_selected_block(2);
        slot.window
            .window()
            .set_position(PhysicalPosition::new(148, 158));
        slot.window.window().set_size(PhysicalSize::new(536, 424));
        Ok(())
    }

    pub(super) fn observe(slot: &ScreenResultWindowSlot) -> Result<Self, String> {
        slot.window.invoke_screen_restore_scroll(48.0, 116.0);
        let scroll = (
            slot.window.get_screen_scroll_x(),
            slot.window.get_screen_scroll_offset(),
        );
        if !slot.is_pinned()
            || slot.window.get_screen_view_mode() != 2
            || scroll.0 <= 0.0
            || scroll.1 <= 0.0
        {
            return Err(format!(
                "could not configure moved pinned DUAL view scroll={scroll:?}"
            ));
        }
        Ok(Self {
            handle: slot.handle(),
            bounds: visible_overlay_bounds(slot.handle())?.ok_or("predecessor is not visible")?,
            selection: Self::selected(slot).ok_or("no selected row in predecessor")?,
            scroll,
        })
    }

    pub(super) fn confirm_waiting(&self, runtime: &RuntimeUi) -> Result<(), String> {
        if visible_overlay_bounds(self.handle)? != Some(self.bounds)
            || runtime
                .screen_result_windows
                .borrow()
                .slot_by_handle(self.handle)
                .is_some()
        {
            return Err(
                "predecessor must stay visible without taking commands while retry prepares".into(),
            );
        }
        Ok(())
    }

    pub(super) fn confirm_revealed(&self, slot: &ScreenResultWindowSlot) -> Result<String, String> {
        let scroll = (
            slot.window.get_screen_scroll_x(),
            slot.window.get_screen_scroll_offset(),
        );
        let bounds = visible_overlay_bounds(slot.handle())?;
        if slot.handle() == self.handle
            || bounds != Some(self.bounds)
            || visible_overlay_bounds(self.handle).is_ok_and(|old| old.is_some())
            || !slot.is_pinned()
            || slot.window.get_screen_view_mode() != 2
            || Self::selected(slot).as_deref() != Some(self.selection.as_str())
            || (scroll.0 - self.scroll.0).abs() > 1.0
            || (scroll.1 - self.scroll.1).abs() > 1.0
        {
            return Err(format!(
                "retry view changed bounds={bounds:?} expected={:?}, scroll={scroll:?} expected={:?}",
                self.bounds, self.scroll
            ));
        }
        Ok(format!(
            "retry_layout_equal=true old_hwnd={} new_hwnd={} bounds={:?} scroll={scroll:?} mode=dual pinned=true selection={}",
            self.handle,
            slot.handle(),
            self.bounds,
            self.selection
        ))
    }

    fn selected(slot: &ScreenResultWindowSlot) -> Option<String> {
        let index = usize::try_from(slot.window.get_screen_selected_block()).ok()?;
        slot.window
            .get_screen_blocks()
            .row_data(index)
            .map(|row| row.block_id.to_string())
    }
}
