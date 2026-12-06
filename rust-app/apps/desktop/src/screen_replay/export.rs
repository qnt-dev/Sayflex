use std::{
    ffi::OsStr,
    path::Path,
    time::{Duration, Instant},
};

use crate::{RuntimeUi, UiText, screen_result_window::ScreenResultWindowSlot, state_text};

const STANDARD_CASES: &[&str] = &["cancel", "original", "translated", "cancel_translated"];
const BLOCKED_ORIGINAL_CASES: &[&str] = &["blocked_original", "retry_original"];

#[derive(Default)]
pub(crate) struct ExportReplay {
    index: usize,
    started: Option<Instant>,
    previous_notice: String,
    blocked_mode: Option<i32>,
    terminal: bool,
    #[cfg(windows)]
    blocked_window: Option<super::PresentedResult>,
}

pub(crate) enum ExportReplayAction {
    SelectMode(i32),
    Open(&'static str),
    Finished,
}

impl ExportReplay {
    pub(crate) fn from_environment() -> Option<Self> {
        let mode = std::env::var_os("SAYFLEX_SCREEN_REPLAY_EXPORT");
        match mode.as_deref() {
            Some(value) if value == OsStr::new("1") => Some(Self::default()),
            #[cfg(windows)]
            Some(value) if value == OsStr::new("blocked-dual") => Some(Self {
                blocked_mode: Some(2),
                ..Self::default()
            }),
            #[cfg(windows)]
            Some(value) if value == OsStr::new("blocked-on-image") => Some(Self {
                blocked_mode: Some(3),
                ..Self::default()
            }),
            #[cfg(windows)]
            Some(value) if value == OsStr::new("terminal-blocked") => Some(Self {
                blocked_mode: Some(3),
                terminal: true,
                ..Self::default()
            }),
            _ => None,
        }
    }

    pub(crate) fn holds_partial_result(&self) -> bool {
        self.blocked_mode.is_some() && !self.terminal
    }

    pub(crate) fn checks_terminal_result(&self) -> bool {
        self.terminal
    }

    pub(crate) fn partial_file_checks_complete(&self) -> bool {
        self.holds_partial_result() && self.index == BLOCKED_ORIGINAL_CASES.len()
    }

    pub(crate) fn poll(
        &mut self,
        slot: &ScreenResultWindowSlot,
        output: &Path,
        runtime: &RuntimeUi,
    ) -> Result<Option<(Option<ExportReplayAction>, String)>, String> {
        let cases = if self.blocked_mode.is_some() {
            BLOCKED_ORIGINAL_CASES
        } else {
            STANDARD_CASES
        };
        let Some(case) = cases.get(self.index).copied() else {
            return Ok(Some((
                Some(ExportReplayAction::Finished),
                "export completed".into(),
            )));
        };
        let window = &slot.window;
        if let Some(mode) = self.blocked_mode {
            if window.get_screen_view_mode() != mode {
                if self.started.is_some() || self.index != 0 {
                    return Err(format!("export view changed during {case}"));
                }
                return Ok(Some((
                    Some(ExportReplayAction::SelectMode(mode)),
                    format!("export select_mode={mode} owner={}", slot.handle()),
                )));
            }
            if self.terminal {
                #[cfg(windows)]
                super::terminal_failure_index(slot)?;
            } else if !window.get_screen_translating() || window.get_screen_copy_ready_blocks() == 0
            {
                return Err(format!("export {case} has no active partial translation"));
            }
            if case == "retry_original" && !output.join("blocked-target-released").is_file() {
                return Ok(None);
            }
        }
        let kind = if case.ends_with("translated") {
            "translated"
        } else {
            "original"
        };
        let notice = window.get_screen_action_notice();
        if let Some(started) = self.started {
            if started.elapsed() > Duration::from_secs(20) {
                return Err(format!(
                    "export {case} did not finish; busy={} notice={notice}",
                    window.get_screen_saving_file()
                ));
            }
            if window.get_screen_saving_file() || !output.join(format!("response-{case}")).is_file()
            {
                return Ok(None);
            }
            let expected = match case {
                "cancel" | "cancel_translated" => notice.as_str() == self.previous_notice,
                "original" => {
                    notice.as_str() == state_text(&runtime.state, UiText::ScreenImageSaved)
                }
                "retry_original" => {
                    notice.as_str() == state_text(&runtime.state, UiText::ScreenImageSaved)
                        && !window.get_screen_file_save_failed()
                }
                "blocked_original" => {
                    notice.as_str() == state_text(&runtime.state, UiText::ScreenImageSaveFailed)
                        && window.get_screen_file_save_failed()
                }
                "translated" => {
                    let template = state_text(&runtime.state, UiText::ScreenTranslatedImageSaved);
                    // Localized templates may put either count first.
                    template.split_once('{').is_some_and(|(prefix, _)| {
                        !prefix.is_empty() && notice.as_str().starts_with(prefix)
                    })
                }
                _ => unreachable!(),
            };
            if !expected {
                return Ok(None);
            }
            let message = format!(
                "export result={case} owner={} notice={notice}",
                slot.handle()
            );
            #[cfg(windows)]
            let message = if let Some(mode) = self.blocked_mode {
                let observed =
                    native_export_window(slot)?.ok_or("export owner is hidden after dialog")?;
                if self.blocked_window != Some(observed) || window.get_screen_notice_height() <= 0.0
                {
                    return Err(format!(
                        "export result={case} changed its visible window: {observed:?}"
                    ));
                }
                let image = format!("{case}-window.png");
                if !save_result_frame(slot, &output.join(&image), self.terminal)? {
                    return Ok(None);
                }
                format!(
                    "{message} mode={mode} translating={} saving=false visible=true frame={image} bounds={:?}",
                    window.get_screen_translating(),
                    observed.bounds
                )
            } else {
                message
            };
            self.index += 1;
            self.started = None;
            return Ok(Some((None, message)));
        }

        #[cfg(windows)]
        if self.blocked_mode.is_some() {
            let Some(observed) = native_export_window(slot)? else {
                return Ok(None);
            };
            if case == "blocked_original" {
                if !save_result_frame(
                    slot,
                    &output.join("before-blocked-window.png"),
                    self.terminal,
                )? {
                    return Ok(None);
                }
                self.blocked_window = Some(observed);
            } else if self.blocked_window != Some(observed) {
                return Err(format!("export window changed before retry: {observed:?}"));
            }
        }

        self.previous_notice = notice.to_string();
        self.started = Some(Instant::now());
        Ok(Some((
            Some(ExportReplayAction::Open(kind)),
            format!("export dialog={case} owner={} kind={kind}", slot.handle()),
        )))
    }
}

#[cfg(windows)]
fn native_export_window(
    slot: &ScreenResultWindowSlot,
) -> Result<Option<super::PresentedResult>, String> {
    let handle = slot.handle();
    rust_platform_windows::visible_overlay_bounds(handle).map(|bounds| {
        bounds.map(|bounds| super::PresentedResult {
            handle,
            bounds,
            crop_size: [
                slot.window.get_screen_image_content_width(),
                slot.window.get_screen_image_content_height(),
            ],
        })
    })
}

#[cfg(windows)]
pub(super) fn save_result_frame(
    slot: &ScreenResultWindowSlot,
    path: &Path,
    wait_for_pixels: bool,
) -> Result<bool, String> {
    use slint::ComponentHandle;

    // Render only this owned Slint component. No desktop capture is involved.
    let window = slot.window.window();
    let pixels = window.take_snapshot().map_err(|error| error.to_string())?;
    if wait_for_pixels
        && !pixels
            .as_bytes()
            .chunks_exact(4)
            .any(|rgba| rgba[3] > 0 && rgba[..3].iter().any(|channel| *channel > 32))
    {
        // Resizing for the editor can leave its new buffer empty until redraw.
        window.request_redraw();
        return Ok(false);
    }
    let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    let mut encoder = png::Encoder::new(file, pixels.width(), pixels.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
    writer
        .write_image_data(pixels.as_bytes())
        .map_err(|error| error.to_string())?;
    writer.finish().map_err(|error| error.to_string())?;
    Ok(true)
}
