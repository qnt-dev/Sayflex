use std::collections::HashMap;

pub fn paragraph_normalize(text: &str) -> String {
    let line_normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    line_normalized
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_owned()
}

pub fn normalized_cer(expected: &str, actual: &str) -> f64 {
    let expected = paragraph_normalize(expected);
    let actual = paragraph_normalize(actual);
    character_edits(&expected, &actual).error_rate()
}

pub(super) struct CharacterEdits {
    pub edits: usize,
    pub reference_characters: usize,
}

impl CharacterEdits {
    pub fn error_rate(&self) -> f64 {
        if self.reference_characters == 0 {
            return if self.edits == 0 { 0.0 } else { 1.0 };
        }
        self.edits as f64 / self.reference_characters as f64
    }
}

pub(super) fn character_edits(expected: &str, actual: &str) -> CharacterEdits {
    let reference = expected.chars().collect::<Vec<_>>();
    let hypothesis = actual.chars().collect::<Vec<_>>();
    CharacterEdits {
        edits: levenshtein_distance(&reference, &hypothesis),
        reference_characters: reference.len(),
    }
}

fn levenshtein_distance(reference: &[char], hypothesis: &[char]) -> usize {
    let mut previous = (0..=hypothesis.len()).collect::<Vec<_>>();
    let mut current = vec![0; hypothesis.len() + 1];

    for (row, expected) in reference.iter().enumerate() {
        current[0] = row + 1;
        for (column, actual) in hypothesis.iter().enumerate() {
            let substitution = previous[column] + usize::from(expected != actual);
            let insertion = current[column] + 1;
            let deletion = previous[column + 1] + 1;
            current[column + 1] = substitution.min(insertion).min(deletion);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[hypothesis.len()]
}

pub fn word_counts(expected: &str, actual: &str) -> (usize, usize, usize) {
    let mut remaining = HashMap::new();
    let mut reference = 0;
    for word in expected.split_whitespace() {
        *remaining.entry(word).or_insert(0) += 1;
        reference += 1;
    }
    let mut recognized = 0;
    let mut matched = 0;
    for word in actual.split_whitespace() {
        recognized += 1;
        if let Some(count) = remaining.get_mut(word)
            && *count > 0
        {
            *count -= 1;
            matched += 1;
        }
    }
    (reference, recognized, matched)
}

#[cfg(test)]
mod tests {
    use super::{normalized_cer, paragraph_normalize, word_counts};

    #[test]
    fn word_counts_treat_duplicates_as_separate_occurrences() {
        assert_eq!(word_counts("one one two", "one two two extra"), (3, 4, 2));
        assert_eq!(word_counts("one", ""), (1, 0, 0));
    }

    #[test]
    fn exact_text_has_zero_character_error_rate() {
        assert_eq!(normalized_cer("abc", "abc"), 0.0);
    }

    #[test]
    fn one_substitution_is_one_third_error() {
        assert_eq!(normalized_cer("abc", "axc"), 1.0 / 3.0);
    }

    #[test]
    fn paragraph_normalization_preserves_lines_but_removes_transport_noise() {
        assert_eq!(paragraph_normalize("A\r\nB  "), "A\nB");
    }

    #[test]
    fn empty_reference_is_well_defined() {
        assert_eq!(normalized_cer("", ""), 0.0);
        assert_eq!(normalized_cer("", "noise"), 1.0);
    }
}
