use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{RuntimeUi, UiText, screen_result_window::ScreenResultWindowSlot, state_text};

#[derive(Default)]
pub(crate) struct ExportReplay {
    index: usize,
    started: Option<Instant>,
    previous_notice: String,
}

pub(crate) enum ExportReplayAction {
    Open(&'static str),
    Finished,
}

impl ExportReplay {
    pub(crate) fn poll(
        &mut self,
        slot: &ScreenResultWindowSlot,
        output: &Path,
        runtime: &RuntimeUi,
    ) -> Result<Option<(Option<ExportReplayAction>, String)>, String> {
        let Some(case) = ["cancel", "original", "translated", "cancel_translated"].get(self.index)
        else {
            return Ok(Some((
                Some(ExportReplayAction::Finished),
                "export completed".into(),
            )));
        };
        let window = &slot.window;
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
            let expected = match *case {
                "cancel" | "cancel_translated" => notice.as_str() == self.previous_notice,
                "original" => {
                    notice.as_str() == state_text(&runtime.state, UiText::ScreenImageSaved)
                }
                "translated" => {
                    let template = state_text(&runtime.state, UiText::ScreenTranslatedImageSaved);
                    template.split_once("{applied}").is_some_and(|(prefix, _)| {
                        !prefix.is_empty() && notice.as_str().starts_with(prefix)
                    })
                }
                _ => unreachable!(),
            };
            if !expected {
                return Ok(None);
            }
            self.index += 1;
            self.started = None;
            return Ok(Some((
                None,
                format!(
                    "export result={case} owner={} notice={notice}",
                    slot.handle()
                ),
            )));
        }
        self.previous_notice = notice.to_string();
        self.started = Some(Instant::now());
        Ok(Some((
            Some(ExportReplayAction::Open(kind)),
            format!("export dialog={case} owner={} kind={kind}", slot.handle()),
        )))
    }
}
