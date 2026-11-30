use std::ops::Range;

#[cfg(test)]
#[path = "command_label_tests.rs"]
mod tests;

pub(super) struct CommandLabel {
    pub(super) word: Range<usize>,
    /// Unquoted commands require this additional anchor in the Russian sentence.
    pub(super) executable: Option<String>,
}

/// The surrounding Spanish text either explicitly names a quoted control or
/// cites a differently spelled command and immediately gives its Spanish gloss.
pub(super) fn command_label(text: &str) -> Option<CommandLabel> {
    if !text.contains(['(', '«', '"', '“']) {
        return None;
    }
    let mut found = None;
    for span in rust_translation_engine::compact_sentence_ranges(text) {
        let sentence = &text[span.clone()];
        for label in sentence.split(|c: char| !c.is_alphabetic()).filter(|word| {
            word.len() >= 2
                && word.as_bytes()[0].is_ascii_uppercase()
                && word.as_bytes()[1..].iter().all(u8::is_ascii_lowercase)
        }) {
            let start = label.as_ptr() as usize - sentence.as_ptr() as usize;
            let before = &sentence[..start];
            let after = &sentence[start + label.len()..];
            let executable = if quoted_control(before, after) {
                None
            } else if let Some(file) = program_executable(before, label, after) {
                Some(file.to_owned())
            } else {
                continue;
            };
            if found.is_some() {
                return None;
            }
            found = Some(CommandLabel {
                word: span.start + start..span.start + start + label.len(),
                executable,
            });
        }
    }
    found
}

#[cfg(test)]
fn command_label_range(text: &str) -> Option<Range<usize>> {
    command_label(text).map(|label| label.word)
}

fn quoted_control(before: &str, after: &str) -> bool {
    for (open, close) in [('«', '»'), ('“', '”'), ('"', '"')] {
        if let Some(before) = before.strip_suffix(open)
            && after.starts_with(close)
            && before.ends_with(char::is_whitespace)
            && before.split_whitespace().next_back().is_some_and(|word| {
                matches!(word.to_lowercase().as_str(), "botón" | "opción" | "comando")
            })
        {
            return true;
        }
    }
    false
}

fn infinitive(word: &str) -> bool {
    word.len() > 3
        && word.chars().all(|c| c.is_alphabetic() && c.is_lowercase())
        && (word.ends_with("ar") || word.ends_with("er") || word.ends_with("ir"))
}

fn program_executable<'a>(before: &'a str, label: &str, after: &str) -> Option<&'a str> {
    let lower = label.to_ascii_lowercase();
    // Only unambiguously foreign-looking spellings in this unquoted form.
    // A Spanish infinitive, including "Descargar", remains normal prose.
    let foreign_spelling = lower.contains(['w', 'k'])
        || lower.contains("pp")
        || lower.ends_with(['t', 'p', 'f', 'k', 'c', 'h']);
    if !foreign_spelling
        || lower.ends_with(['a', 'e', 'i', 'o', 'u', 'r', 'n', 's'])
        || !before.ends_with(char::is_whitespace)
        || !after.starts_with(char::is_whitespace)
    {
        return None;
    }
    let (gloss, tail) = after.trim_start().strip_prefix('(')?.split_once(')')?;
    if !terminal_tail(tail) {
        return None;
    }
    let mut words = gloss.split_whitespace();
    if !words.next().is_some_and(infinitive)
        || !matches!(words.next(), Some("al" | "a" | "en"))
        || !words.any(|w| w.chars().all(char::is_alphabetic))
    {
        return None;
    }
    let (earlier, action) = before.rsplit_once(',')?;
    let mut action_words = action.split_whitespace();
    if !action_words.next().is_some_and(infinitive)
        || !matches!(action_words.next_back(), Some("y" | "e"))
        || action_words.next().is_none()
    {
        return None;
    }
    let mut files = rust_app_core::text_values::technical_literal_spans(earlier)
        .into_iter()
        .filter_map(|(start, end)| {
            let path = &earlier[start..end];
            (path.to_ascii_lowercase().ends_with(".exe")
                && earlier[..start]
                    .trim_end_matches(['"', '«', '“'])
                    .split_whitespace()
                    .next_back()
                    .is_some_and(|verb| {
                        matches!(
                            verb.to_lowercase().as_str(),
                            "ejecutar" | "abrir" | "iniciar"
                        )
                    }))
            .then_some(path)
        });
    let file = files.next()?;
    files.next().is_none().then_some(file)
}

fn terminal_tail(tail: &str) -> bool {
    matches!(tail.trim(), "" | "." | "!" | "?")
}

fn russian_infinitive(word: &str) -> bool {
    word.chars().all(|c| matches!(c, 'а'..='я' | 'ё'))
        && ["ть", "ться", "ти", "чь"]
            .iter()
            .any(|ending| word.ends_with(*ending))
}

/// An unquoted command whose Spanish gloss describes sending the key assignments
/// to the keyboard. Its executable and unique label have already been verified.
pub(super) fn keyboard_transfer_range(text: &str, label: &Range<usize>) -> Option<Range<usize>> {
    let (_, action) = text[..label.start].rsplit_once(',')?;
    if action.trim() != "asignar tecla por tecla y" {
        return None;
    }
    let after = &text[label.end..];
    let gloss = after.trim_start().strip_prefix("(bajar al teclado)")?;
    Some(label.start - action.trim_start().len()..text.len() - gloss.len())
}

/// Find the localized command only when the translation supplies the same
/// structural anchors. Keeping inference unmasked here preserves the meaning of
/// the launch instruction and its destination gloss.
pub(super) fn localized_label_range(
    text: &str,
    filename: &str,
    original_label: &str,
) -> Option<Range<usize>> {
    let mut files = rust_app_core::text_values::technical_literal_spans(text)
        .into_iter()
        .filter(|&(start, end)| &text[start..end] == filename);
    let (start, end) = files.next()?;
    if files.next().is_some() {
        return None;
    }
    let sentence = rust_translation_engine::compact_sentence_ranges(text)
        .into_iter()
        .find(|span| span.start <= start && end <= span.end)?;
    let after_file = &text[end..sentence.end];
    let (before_gloss, notes) = after_file.split_once('(')?;
    let (gloss, tail) = notes.split_once(')')?;
    if !terminal_tail(tail) {
        return None;
    }
    let (_, action) = before_gloss.rsplit_once(',')?;
    let mut words = action.split_whitespace();
    let label = words.next_back()?;
    if words.next_back() != Some("и") || words.next().is_none() {
        return None;
    }
    let label_is_original = label == original_label;
    if crate::glossary::phrase_ranges(text, original_label).count()
        != usize::from(label_is_original)
        || (!label_is_original
            && !(label.starts_with(|c: char| matches!(c, 'А'..='Я' | 'Ё'))
                && label.chars().skip(1).all(|c| c.is_lowercase())
                && russian_infinitive(&label.to_lowercase())))
    {
        return None;
    }
    let mut notes = gloss.split_whitespace();
    if !notes.next().is_some_and(russian_infinitive)
        || !matches!(notes.next(), Some("на" | "в" | "во"))
        || !notes
            .next()
            .is_some_and(|object| object.chars().all(|c| matches!(c, 'а'..='я' | 'ё')))
    {
        return None;
    }
    let start = label.as_ptr() as usize - text.as_ptr() as usize;
    Some(start..start + label.len())
}
