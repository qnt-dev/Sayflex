use rust_protocol::{BlockCompletion, ScreenBlockId, TranslationWorkerEvent};

#[derive(Default)]
pub(super) struct PresentationReplay {
    first: Option<ScreenBlockId>,
    pending: Vec<TranslationWorkerEvent>,
    released: bool,
}

impl PresentationReplay {
    pub(super) fn hold(
        &mut self,
        event: &TranslationWorkerEvent,
        selected_failure: Option<&str>,
    ) -> bool {
        if self.released {
            return false;
        }
        if self.first.is_none() {
            if let TranslationWorkerEvent::ScreenBlockPartial { block_id, .. } = event {
                if selected_failure == Some(block_id.as_str()) {
                    self.pending.push(event.clone());
                    return true;
                }
                self.first = Some(block_id.clone());
            }
            return false;
        }
        self.pending.push(event.clone());
        true
    }

    pub(super) fn release(
        &mut self,
        controlled_failure: bool,
        selected_failure: Option<&str>,
    ) -> Result<Option<Vec<TranslationWorkerEvent>>, String> {
        let Some(TranslationWorkerEvent::ScreenBlocksCompleted { blocks, .. }) =
            self.pending.last_mut()
        else {
            return Ok(None);
        };
        let mut failed_id = None;
        if controlled_failure {
            let row = blocks
                .iter_mut()
                .rev()
                .find(|row| {
                    row.completion == BlockCompletion::Completed
                        && Some(&row.block_id) != self.first.as_ref()
                        && selected_failure.is_none_or(|id| row.block_id.as_str() == id)
                })
                .ok_or("controlled row failure requires a second completed block")?;
            row.completion = BlockCompletion::Failed;
            row.translated_text.clear();
            row.failure_message = Some("operation_deadline".into());
            failed_id = Some(row.block_id.clone());
        }
        let events = std::mem::take(&mut self.pending)
            .into_iter()
            .filter(|event| {
                !matches!(event, TranslationWorkerEvent::ScreenBlockPartial { block_id, .. }
                    if failed_id.as_ref() == Some(block_id))
            })
            .collect();
        self.released = true;
        Ok(Some(events))
    }
}
