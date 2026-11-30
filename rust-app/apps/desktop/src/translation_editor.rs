use rust_protocol::{RequestId, ScreenBlockId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditorDraftKey {
    pub(crate) request_id: RequestId,
    pub(crate) block_id: ScreenBlockId,
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorPhase {
    Editing,
    Saving,
    SaveFailed,
    Cancelled,
}

#[derive(Debug, Clone)]
pub(crate) struct TranslationEditorState {
    session_id: RequestId,
    key: EditorDraftKey,
    source: String,
    baseline: String,
    translation: String,
    phase: EditorPhase,
    pending_operation: Option<RequestId>,
    error: Option<String>,
    retryable: bool,
}

impl TranslationEditorState {
    pub(crate) fn begin(key: EditorDraftKey, source: String, baseline: String) -> Self {
        Self {
            session_id: RequestId::new(),
            key,
            source,
            translation: baseline.clone(),
            baseline,
            phase: EditorPhase::Editing,
            pending_operation: None,
            error: None,
            retryable: false,
        }
    }

    pub(crate) fn key(&self) -> &EditorDraftKey {
        &self.key
    }

    pub(crate) fn session_id(&self) -> RequestId {
        self.session_id
    }

    pub(crate) fn accepts_action(&self, session_id: RequestId) -> bool {
        self.session_id == session_id
            && matches!(self.phase, EditorPhase::Editing | EditorPhase::SaveFailed)
    }

    pub(crate) fn can_switch_block(&self, draft_source: &str, draft_translation: &str) -> bool {
        self.phase == EditorPhase::Editing
            && draft_source == self.source
            && draft_translation == self.baseline
    }

    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    pub(crate) fn translation(&self) -> &str {
        &self.translation
    }

    pub(crate) fn set_translation(&mut self, translation: String) {
        if matches!(self.phase, EditorPhase::Editing | EditorPhase::SaveFailed) {
            self.translation = translation;
            self.error = None;
            self.retryable = false;
            self.phase = EditorPhase::Editing;
        }
    }

    pub(crate) fn phase(&self) -> EditorPhase {
        self.phase
    }

    pub(crate) fn changed(&self) -> bool {
        self.translation != self.baseline
    }

    pub(crate) fn begin_commit(&mut self) -> Option<RequestId> {
        if !matches!(self.phase, EditorPhase::Editing | EditorPhase::SaveFailed) {
            return None;
        }
        let operation_id = RequestId::new();
        self.phase = EditorPhase::Saving;
        self.pending_operation = Some(operation_id);
        self.error = None;
        Some(operation_id)
    }

    pub(crate) fn begin_retry(&mut self) -> Option<RequestId> {
        (self.phase == EditorPhase::SaveFailed && self.retryable)
            .then(|| self.begin_commit())
            .flatten()
    }

    pub(crate) fn fail(&mut self, operation_id: RequestId, error: String, retryable: bool) -> bool {
        if self.pending_operation != Some(operation_id) || self.phase != EditorPhase::Saving {
            return false;
        }
        self.pending_operation = None;
        self.error = Some(error);
        self.retryable = retryable;
        self.phase = EditorPhase::SaveFailed;
        true
    }

    pub(crate) fn fail_pending_save(&mut self, error: String) -> bool {
        self.pending_operation
            .is_some_and(|operation_id| self.fail(operation_id, error, true))
    }

    pub(crate) fn finish_glossary_save(&mut self, operation_id: RequestId) -> bool {
        if self.pending_operation != Some(operation_id) || self.phase != EditorPhase::Saving {
            return false;
        }
        self.pending_operation = None;
        self.error = None;
        self.retryable = false;
        // Updating a glossary term does not commit either field to this image.
        self.phase = EditorPhase::Editing;
        true
    }

    pub(crate) fn cancel(&mut self) {
        self.pending_operation = None;
        self.phase = EditorPhase::Cancelled;
    }
}

pub(crate) fn host_editor_should_close(
    active_host_window: Option<u64>,
    retiring_host_window: u64,
) -> bool {
    active_host_window == Some(retiring_host_window)
}

#[cfg(test)]
mod tests {
    use rust_protocol::{RequestId, ScreenBlockId};

    use super::{EditorDraftKey, EditorPhase, TranslationEditorState, host_editor_should_close};

    #[test]
    fn switching_keeps_edits_to_either_field_and_waits_for_save() {
        let key = EditorDraftKey {
            request_id: RequestId::new(),
            block_id: ScreenBlockId::from("alpha"),
            revision: 1,
        };
        let mut editor = TranslationEditorState::begin(key, "Alpha".into(), "Альфа".into());
        let session = editor.session_id();
        assert!(editor.can_switch_block("Alpha", "Альфа"));
        assert!(!editor.can_switch_block("Alpha", "Ручная правка"));
        assert!(!editor.can_switch_block("Alpha term", "Альфа"));
        editor.set_translation("Ручная правка".into());
        let sending = editor.begin_commit().unwrap();
        assert!(!editor.can_switch_block("Alpha", "Альфа"));
        assert!(!editor.accepts_action(session));
        assert!(editor.fail_pending_save("worker exited".into()));
        assert!(!editor.finish_glossary_save(sending));
        assert!(editor.accepts_action(session));
        assert!(!editor.can_switch_block("Alpha", "Ручная правка"));
        assert_eq!(editor.translation(), "Ручная правка");
        let retry = editor
            .begin_retry()
            .expect("retry after the worker restarts");
        assert_ne!(retry, sending);
        assert_eq!(editor.key().block_id.as_str(), "alpha");
    }

    #[test]
    fn saving_a_glossary_term_keeps_the_image_draft_open_and_dirty() {
        let key = EditorDraftKey {
            request_id: RequestId::new(),
            block_id: ScreenBlockId::from("software"),
            revision: 4,
        };
        let mut editor = TranslationEditorState::begin(key.clone(), "Ul".into(), "Ул".into());
        let session = editor.session_id();
        editor.set_translation("Интерфейс".into());
        let operation = editor.begin_commit().unwrap();

        assert!(editor.finish_glossary_save(operation));
        assert_eq!(editor.key(), &key);
        assert!(editor.accepts_action(session));
        assert_eq!(editor.translation(), "Интерфейс");
        assert!(!editor.can_switch_block("UI", "Интерфейс"));
        assert!(!editor.can_switch_block("UI", "Ул"));
        assert!(!editor.can_switch_block("Ul", "Интерфейс"));
        assert!(editor.can_switch_block("Ul", "Ул"));
        assert!(!editor.finish_glossary_save(operation));
        assert!(editor.begin_retry().is_none());
    }

    #[test]
    fn reopening_the_same_block_does_not_accept_old_queued_actions() {
        let key = EditorDraftKey {
            request_id: RequestId::new(),
            block_id: ScreenBlockId::from("alpha"),
            revision: 1,
        };
        let before = TranslationEditorState::begin(key.clone(), "Alpha".into(), "Альфа".into());
        let after = TranslationEditorState::begin(key, "Alpha".into(), "Альфа".into());
        assert!(!after.accepts_action(before.session_id()));
        assert!(after.accepts_action(after.session_id()));
    }

    #[test]
    fn failed_save_preserves_the_draft_and_is_retryable() {
        let key = EditorDraftKey {
            request_id: RequestId::new(),
            block_id: ScreenBlockId::from("block"),
            revision: 3,
        };
        let mut editor =
            TranslationEditorState::begin(key.clone(), "source".to_owned(), "machine".to_owned());
        editor.set_translation("corrected".to_owned());
        assert_eq!(editor.phase(), EditorPhase::Editing);
        assert_eq!(editor.translation(), "corrected");

        let first = editor.begin_commit().expect("first operation");
        editor.fail(first, "disk full".to_owned(), true);
        assert_eq!(editor.phase(), EditorPhase::SaveFailed);
        assert_eq!(editor.translation(), "corrected");
        let retry = editor.begin_retry().expect("retry operation");
        assert_ne!(first, retry);
        assert_eq!(editor.key(), &key);
    }

    #[test]
    fn stale_completion_cannot_close_a_newer_draft() {
        let mut editor = TranslationEditorState::begin(
            EditorDraftKey {
                request_id: RequestId::new(),
                block_id: ScreenBlockId::from("one"),
                revision: 0,
            },
            "one".to_owned(),
            "один".to_owned(),
        );
        let stale = editor.begin_commit().unwrap();
        editor.cancel();
        editor = TranslationEditorState::begin(
            EditorDraftKey {
                request_id: RequestId::new(),
                block_id: ScreenBlockId::from("two"),
                revision: 7,
            },
            "two".to_owned(),
            "два".to_owned(),
        );
        assert!(!editor.finish_glossary_save(stale));
        assert_eq!(editor.phase(), EditorPhase::Editing);
    }

    #[test]
    fn only_the_editor_owned_by_a_retiring_host_is_closed() {
        assert!(host_editor_should_close(Some(42), 42));
        assert!(!host_editor_should_close(Some(42), 77));
        assert!(!host_editor_should_close(None, 42));
    }
}
