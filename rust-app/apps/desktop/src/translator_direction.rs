use rust_protocol::{RequestId, TranslationLanguage};

type Pair = (TranslationLanguage, TranslationLanguage);

struct DisplayedTranslation {
    source: String,
    result: String,
    pair: Pair,
    fixed_by_swap: bool,
}

#[derive(Default)]
pub(crate) struct TranslatorDirection {
    submitted: Option<RequestId>,
    displayed: Option<DisplayedTranslation>,
}

impl TranslatorDirection {
    pub(crate) fn submit(&mut self, request_id: RequestId, source: &str) -> Option<Pair> {
        self.submitted = Some(request_id);
        if let Some(shown) = &mut self.displayed
            && shown.fixed_by_swap
            && shown.source == source
        {
            // A retry can reuse the requested direction while its previous
            // result is cleared or replaced with streaming output.
            shown.result.clear();
            return Some(shown.pair);
        }
        self.displayed = None;
        None
    }

    pub(crate) fn complete(
        &mut self,
        request_id: RequestId,
        visible_source: &str,
        submitted_source: &str,
        result: &str,
        pair: Pair,
    ) {
        if self.submitted != Some(request_id) {
            return;
        }
        self.submitted = None;
        if visible_source.trim() != submitted_source || result.trim().is_empty() {
            self.displayed = None;
            return;
        }
        let fixed_by_swap = self
            .displayed
            .as_ref()
            .is_some_and(|shown| shown.fixed_by_swap);
        self.displayed = Some(DisplayedTranslation {
            source: visible_source.to_owned(),
            result: result.to_owned(),
            pair,
            fixed_by_swap,
        });
    }

    pub(crate) fn swap(&mut self, source: &str, result: &str) -> Option<Pair> {
        self.submitted = None;
        if let Some(shown) = &mut self.displayed
            && !result.is_empty()
            && shown.source == source
            && shown.result == result
        {
            std::mem::swap(&mut shown.source, &mut shown.result);
            shown.pair = (shown.pair.1, shown.pair.0);
            shown.fixed_by_swap = true;
            return Some(shown.pair);
        }
        self.displayed = None;
        None
    }

    pub(crate) fn source_edited(&mut self) -> bool {
        self.submitted = None;
        self.displayed
            .take()
            .is_some_and(|shown| shown.fixed_by_swap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TranslationLanguage::{English, Russian, Spanish};

    #[test]
    fn swap_reverses_the_completed_pair_and_user_edits_restore_detection() {
        let mut state = TranslatorDirection::default();
        let first = RequestId::new();
        assert_eq!(state.submit(first, "Buen día"), None);
        state.complete(
            first,
            "Buen día",
            "Buen día",
            "Good morning",
            (Spanish, English),
        );
        assert_eq!(
            state.swap("Buen día", "Good morning"),
            Some((English, Spanish))
        );
        assert_eq!(
            state.swap("Good morning", "Buen día"),
            Some((Spanish, English))
        );
        assert_eq!(
            state.swap("Buen día", "Good morning"),
            Some((English, Spanish))
        );

        assert_eq!(
            state.submit(RequestId::new(), "Good morning"),
            Some((English, Spanish))
        );
        let retry = RequestId::new();
        assert_eq!(
            state.submit(retry, "Good morning"),
            Some((English, Spanish))
        );
        state.source_edited();
        // Even editing back to the same words cannot let the old reply rearm Swap.
        state.complete(
            retry,
            "Good morning",
            "Good morning",
            "Buen día",
            (English, Spanish),
        );
        assert_eq!(state.swap("Good morning", "Buen día"), None);
        assert_eq!(state.submit(RequestId::new(), "A different phrase"), None);

        let current = RequestId::new();
        assert_eq!(state.submit(current, "Start the timer"), None);
        state.complete(
            current,
            "Start the timer",
            "Start the timer",
            "Запустите таймер",
            (English, Russian),
        );
        assert_eq!(state.swap("Changed source", "Запустите таймер"), None);
    }
}
