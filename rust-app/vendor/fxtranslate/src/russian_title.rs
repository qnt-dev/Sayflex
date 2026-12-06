use super::{CheckedTranslation, Engine};
use std::collections::BTreeSet;

impl Engine {
    /// Opt-in decoder for a short English field ending in a title-cased noun.
    /// Source tokens and encoder state are identical in both decoder passes.
    pub fn translate_ru_title_field_checked(&self, text: &str, head: &str) -> CheckedTranslation {
        self.translate_ru_title_field_while(text, head, &|| true)
            .expect("an unconditional translation cannot be cancelled")
    }

    /// The title vocabulary retry shares the same cancellation as the first pass.
    pub fn translate_ru_title_field_while(
        &self,
        text: &str,
        head: &str,
        should_continue: &impl Fn() -> bool,
    ) -> Option<CheckedTranslation> {
        if !should_continue() {
            return None;
        }
        let Some(shortlist) = &self.shortlist else {
            return self.translate_long_while(text, should_continue);
        };
        let src = self.src_vocab.encode_with_eos(text);
        if text.split_whitespace().next_back() != Some(head)
            || src.len() > crate::segment::MAX_SOURCE_TOKENS
        {
            return self.translate_long_while(text, should_continue);
        }
        let context = self.encode_while(&src, should_continue)?;
        let decode = |candidates: &[u32]| {
            let (tokens, stop) = self.greedy_from_context_while(
                &context,
                src.len(),
                Some(candidates),
                should_continue,
            )?;
            Some(CheckedTranslation {
                text: self.trg_vocab.decode(&tokens),
                terminations: vec![stop],
            })
        };
        let candidates = shortlist.candidates(&src, self.shared_vocab);
        let first = decode(&candidates)?;
        if !first.is_complete() {
            return Some(first);
        }
        let Some((prefix, word, suffix)) = last_word(&first.text) else {
            return Some(first);
        };
        let head_ids = self.src_vocab.encode(head);
        // Only a piece listed as a translation of *every* subword in this noun
        // is evidence. Frequent candidates shared by all shortlists do not count.
        let roots = shortlist
            .shared_lexical_translations(&head_ids)
            .into_iter()
            .map(|id| self.trg_vocab.piece(id));
        let Some(root) = partial_russian_root(word, roots) else {
            return Some(first);
        };
        let mut letters = root.chars();
        let capitalized: String = letters
            .next()
            .unwrap()
            .to_uppercase()
            .chain(letters)
            .collect();
        let pieces = self.trg_vocab.encode(&capitalized);
        if self.trg_vocab.decode(&pieces) != capitalized {
            return Some(first);
        }
        let mut expanded: BTreeSet<_> = candidates.iter().copied().collect();
        expanded.extend(pieces);
        if expanded.len() == candidates.len() {
            return Some(first);
        }

        let second = decode(&shortlist.padded(expanded))?;
        Some(
            if second.is_complete() && restores_field_value(&second.text, prefix, suffix, root) {
                second
            } else {
                first
            },
        )
    }
}

fn restores_field_value(text: &str, prefix: &str, suffix: &str, root: &str) -> bool {
    last_word(text).is_some_and(|(start, word, end)| {
        start == prefix && end == suffix && word.to_lowercase().starts_with(root)
    })
}

fn last_word(text: &str) -> Option<(&str, &str, &str)> {
    let body = text.trim_end_matches(|c: char| !c.is_alphabetic());
    let word = body.rsplit(|c: char| !c.is_alphabetic()).next()?;
    if word.is_empty() {
        return None;
    }
    Some((&body[..body.len() - word.len()], word, &text[body.len()..]))
}

fn partial_russian_root<'a>(word: &str, roots: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let lower_letter = |c| matches!(c, 'а'..='я' | 'ё');
    let mut letters = word.chars();
    if !matches!(letters.next()?, 'А'..='Я' | 'Ё') || !letters.all(lower_letter) {
        return None;
    }
    let lower = word.to_lowercase();
    let mut best = None;
    let mut longest = 0;
    for piece in roots {
        let root = piece.trim_start_matches('▁');
        let len = root.chars().count();
        if len < 4 || !root.chars().all(lower_letter) {
            continue;
        }
        if lower.starts_with(root) {
            return None;
        }
        let common = lower
            .chars()
            .zip(root.chars())
            .take_while(|(a, b)| a == b)
            .count();
        if common < 4 || 3 * common < 2 * len || common == lower.chars().count() {
            continue;
        }
        if common > longest {
            best = Some(root);
            longest = common;
        } else if common == longest && best != Some(root) {
            best = None;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capitalized_partial_root_must_have_one_best_lexical_match() {
        let roots = ["▁клавиш", "клавиатур"];
        for damaged in ["Клавиатуша", "Клавиабора"] {
            assert_eq!(
                partial_russian_root(damaged, roots.into_iter()),
                Some("клавиатур")
            );
        }
        assert_eq!(
            partial_russian_root("Сенсабель", ["сенсор"].into_iter()),
            Some("сенсор")
        );
        assert_eq!(
            partial_russian_root("Сенсабель", ["сенсор", "сенсит"].into_iter()),
            None
        );
        assert_eq!(partial_russian_root("Клавиатура", roots.into_iter()), None);
        assert_eq!(partial_russian_root("клавиатуша", roots.into_iter()), None);
        assert_eq!(partial_russian_root("КЛАВИАТУША", roots.into_iter()), None);
        assert_eq!(partial_russian_root("Клав", roots.into_iter()), None);
        assert_eq!(last_word("Имя: Деталь."), Some(("Имя: ", "Деталь", ".")));
    }

    #[test]
    fn retry_must_restore_the_lexical_root_and_preserve_the_entire_field() {
        assert!(restores_field_value("2 * Датчик.", "2 * ", ".", "датчик"));
        for rejected in [
            "3 * Датчик.",
            "2 * Сенсор.",
            "2 * Датчик",
            "2 * Лишний Датчик.",
        ] {
            assert!(!restores_field_value(rejected, "2 * ", ".", "датчик"));
        }
    }
}
