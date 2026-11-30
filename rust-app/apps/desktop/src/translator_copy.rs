use std::collections::HashSet;

use rust_protocol::RequestId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub(crate) enum CopyFeedback {
    Idle = 0,
    Pending = 1,
    Copied = 2,
    Failed = 3,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CopyReceipt {
    Unrelated,
    Superseded,
    Current(CopyFeedback),
}

#[derive(Default)]
pub(crate) struct TranslatorCopy {
    // Keep ownership of commands already sent after their visible result is
    // replaced, so their replies cannot reach other InputHost reply handlers.
    awaiting_receipt: HashSet<RequestId>,
    current: Option<(RequestId, String)>,
}

impl TranslatorCopy {
    pub(crate) fn start(&mut self, displayed: &str) -> Option<RequestId> {
        if self.current.is_some() || displayed.trim().is_empty() {
            return None;
        }
        let request_id = RequestId::new();
        self.awaiting_receipt.insert(request_id);
        self.current = Some((request_id, displayed.to_owned()));
        Some(request_id)
    }

    pub(crate) fn invalidate(&mut self) {
        self.current = None;
    }

    pub(crate) fn receive(
        &mut self,
        request_id: RequestId,
        displayed: Option<&str>,
        copied: bool,
    ) -> CopyReceipt {
        if !self.awaiting_receipt.remove(&request_id) {
            return CopyReceipt::Unrelated;
        }
        let Some((_, text)) = self.current.take_if(|(id, _)| *id == request_id) else {
            return CopyReceipt::Superseded;
        };
        CopyReceipt::Current(feedback_for(&text, displayed, copied))
    }

    pub(crate) fn worker_stopped(&mut self, displayed: Option<&str>) -> Option<CopyFeedback> {
        self.awaiting_receipt.clear();
        self.current
            .take()
            .map(|(_, text)| feedback_for(&text, displayed, false))
    }
}

fn feedback_for(requested: &str, displayed: Option<&str>, copied: bool) -> CopyFeedback {
    if displayed != Some(requested) {
        CopyFeedback::Idle
    } else if copied {
        CopyFeedback::Copied
    } else {
        CopyFeedback::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translator_copy_waits_for_current_worker_receipt() {
        let mut copy = TranslatorCopy::default();
        let result = "The blue button starts the timer.";
        let displayed = Some(result);
        assert_eq!(copy.start("  "), None);

        let first = copy.start(result).unwrap();
        assert_eq!(copy.start(result), None, "one click queues one command");
        assert_eq!(
            copy.receive(RequestId::new(), displayed, true),
            CopyReceipt::Unrelated
        );
        assert_eq!(
            copy.start(result),
            None,
            "unrelated receipts leave the copy pending"
        );
        assert_eq!(
            copy.receive(first, displayed, false),
            CopyReceipt::Current(CopyFeedback::Failed)
        );

        let stale_after_close = copy.start(result).unwrap();
        copy.invalidate();
        let reopened = copy.start(result).unwrap();
        assert_ne!(stale_after_close, reopened);
        assert_eq!(
            copy.receive(stale_after_close, displayed, true),
            CopyReceipt::Superseded,
            "an older receipt must not confirm the reopened window, even with identical text"
        );
        assert_eq!(copy.start(result), None);
        assert_eq!(
            copy.receive(reopened, displayed, true),
            CopyReceipt::Current(CopyFeedback::Copied)
        );
        assert_eq!(
            copy.receive(reopened, displayed, true),
            CopyReceipt::Unrelated
        );

        let old_result = copy.start(result).unwrap();
        assert_eq!(
            copy.receive(old_result, Some("A newer translation."), true),
            CopyReceipt::Current(CopyFeedback::Idle)
        );
        let broken_worker = copy.start(result).unwrap();
        assert_eq!(copy.worker_stopped(displayed), Some(CopyFeedback::Failed));
        assert_eq!(
            copy.receive(broken_worker, displayed, true),
            CopyReceipt::Unrelated
        );
        assert!(
            copy.start(result).is_some(),
            "copy can be retried after worker restart"
        );
    }
}
