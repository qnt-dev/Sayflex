//! The words a user taught the dictation.
//!
//! Each word works in two places. Its spelling is offered to the recognizer
//! before it listens, and what the recognizer still gets wrong is replaced in
//! the finished text. The second half does not depend on the recognizer, so it
//! also covers cloud services.

use rust_protocol::DictationWord;

pub const MAX_WORDS: usize = 500;
pub const MAX_WRITTEN_CHARS: usize = 200;
const MAX_HEARD_VARIANTS: usize = 20;
const MAX_HEARD_CHARS: usize = 80;
/// Whisper reads at most 224 tokens before the audio, and the end of the
/// previous segment needs its share of them.
const MAX_HINT_CHARS: usize = 300;
/// Longer entries are phrases to insert, not names to recognize.
const MAX_HINT_WORD_CHARS: usize = 40;

/// The word as it will be stored, or `None` when there is nothing to write.
#[must_use]
pub fn normalized(written: &str, heard: &str) -> Option<DictationWord> {
    let written = shortened(written, MAX_WRITTEN_CHARS);
    if written.is_empty() {
        return None;
    }
    let mut variants: Vec<String> = Vec::new();
    for variant in heard.split([',', ';', '\n']) {
        let variant = shortened(variant, MAX_HEARD_CHARS);
        let pattern = pattern(&variant);
        if pattern.is_empty() || variants.iter().any(|known| self::pattern(known) == pattern) {
            continue;
        }
        variants.push(variant);
        if variants.len() == MAX_HEARD_VARIANTS {
            break;
        }
    }
    Some(DictationWord {
        written,
        heard: variants,
    })
}

/// Drops what an edited settings file may hold but the page cannot create.
#[must_use]
pub fn normalized_list(words: &[DictationWord]) -> Vec<DictationWord> {
    let mut list: Vec<DictationWord> = Vec::new();
    for word in words {
        if list.len() == MAX_WORDS {
            break;
        }
        if let Some(word) = normalized(&word.written, &word.heard.join(","))
            && !list.iter().any(|known| known.written == word.written)
        {
            list.push(word);
        }
    }
    list
}

fn shortened(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(limit).collect::<String>().trim().into()
}

/// The spellings the recognizer should expect, newest first as in the list.
#[must_use]
pub fn recognition_hint(words: &[DictationWord]) -> Option<String> {
    let mut hint = String::new();
    let mut length = 0;
    for word in words {
        let chars = word.written.chars().count();
        if chars > MAX_HINT_WORD_CHARS || length + chars + 2 > MAX_HINT_CHARS {
            continue;
        }
        if !hint.is_empty() {
            hint.push_str(", ");
        }
        hint.push_str(&word.written);
        length += chars + 2;
    }
    if hint.is_empty() {
        return None;
    }
    hint.push('.');
    Some(hint)
}

struct Rule {
    /// Folded characters, one space between words.
    pattern: Vec<char>,
    written: String,
}

/// Puts the taught spellings into a finished text.
#[derive(Default)]
pub struct WordReplacements {
    rules: Vec<Rule>,
}

impl WordReplacements {
    #[must_use]
    pub fn new(words: &[DictationWord]) -> Self {
        let mut rules: Vec<Rule> = Vec::new();
        // What the user listed as misheard outranks another word's own
        // spelling, which only corrects the capitals.
        let heard = words
            .iter()
            .flat_map(|word| word.heard.iter().map(move |heard| (heard, word)));
        let written = words.iter().map(|word| (&word.written, word));
        for (from, word) in heard.chain(written) {
            let pattern = pattern(from);
            if !pattern.is_empty() && !rules.iter().any(|rule| rule.pattern == pattern) {
                rules.push(Rule {
                    pattern,
                    written: word.written.clone(),
                });
            }
        }
        // "New York Times" must win over "New York".
        rules.sort_by_key(|rule| std::cmp::Reverse(rule.pattern.len()));
        Self { rules }
    }

    /// One pass from left to right: a replaced word is never replaced again.
    #[must_use]
    pub fn apply(&self, text: &str) -> String {
        if self.rules.is_empty() {
            return text.to_owned();
        }
        let source: Vec<char> = text.chars().collect();
        let mut result = String::with_capacity(text.len());
        let mut index = 0;
        while index < source.len() {
            let matched = is_edge(&source, index).then(|| {
                self.rules
                    .iter()
                    .find_map(|rule| Some((rule, matched_end(&source, index, &rule.pattern)?)))
            });
            if let Some((rule, end)) = matched.flatten() {
                if keeps_capital(&source, index, &rule.written) {
                    let mut written = rule.written.chars();
                    result.extend(written.next().into_iter().flat_map(char::to_uppercase));
                    result.push_str(written.as_str());
                } else {
                    result.push_str(&rule.written);
                }
                index = end;
            } else {
                result.push(source[index]);
                index += 1;
            }
        }
        result
    }
}

fn is_separator(character: char) -> bool {
    character.is_whitespace() || matches!(character, '-' | '\u{2010}' | '\u{2011}')
}

fn folded(character: char) -> char {
    match character.to_lowercase().next().unwrap_or(character) {
        'ё' => 'е',
        lowercase => lowercase,
    }
}

fn pattern(text: &str) -> Vec<char> {
    let mut pattern = Vec::new();
    for character in text.chars() {
        if !is_separator(character) {
            pattern.push(folded(character));
        } else if pattern.last().is_some_and(|last| *last != ' ') {
            pattern.push(' ');
        }
    }
    if pattern.last() == Some(&' ') {
        pattern.pop();
    }
    if pattern.iter().any(|character| character.is_alphanumeric()) {
        pattern
    } else {
        Vec::new()
    }
}

fn matched_end(source: &[char], start: usize, pattern: &[char]) -> Option<usize> {
    let mut index = start;
    for &expected in pattern {
        if expected == ' ' {
            let separators = source[index..]
                .iter()
                .take_while(|character| is_separator(**character))
                .count();
            if separators == 0 {
                return None;
            }
            index += separators;
        } else if source.get(index).copied().map(folded) == Some(expected) {
            index += 1;
        } else {
            return None;
        }
    }
    is_edge(source, index).then_some(index)
}

/// Whether a word may begin or end between these two characters.
fn is_edge(source: &[char], index: usize) -> bool {
    let (Some(before), Some(after)) = (
        index.checked_sub(1).and_then(|index| source.get(index)),
        source.get(index),
    ) else {
        return true;
    };
    let inside_word = |character: &char| character.is_alphanumeric() || *character == '_';
    !inside_word(before)
        || !inside_word(after)
        || is_written_without_spaces(*before)
        || is_written_without_spaces(*after)
}

/// Chinese, Japanese and Thai have no spaces between words, and Korean
/// attaches its particles to the word.
fn is_written_without_spaces(character: char) -> bool {
    matches!(
        character,
        '\u{0E00}'..='\u{0EFF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

/// A phrase taught in lowercase still begins a sentence with a capital.
fn keeps_capital(source: &[char], start: usize, written: &str) -> bool {
    source[start].is_uppercase()
        && !written.chars().any(char::is_uppercase)
        && source[..start]
            .iter()
            .rev()
            .find(|character| {
                !character.is_whitespace() && !matches!(character, '"' | '«' | '“' | '„' | '(')
            })
            .is_none_or(|character| matches!(character, '.' | '!' | '?' | '…'))
}

#[cfg(test)]
mod tests {
    use rust_protocol::DictationWord;

    use super::{MAX_HINT_CHARS, WordReplacements, normalized, normalized_list, recognition_hint};

    fn word(written: &str, heard: &str) -> DictationWord {
        normalized(written, heard).expect("a word with a spelling")
    }

    fn apply(words: &[DictationWord], text: &str) -> String {
        WordReplacements::new(words).apply(text)
    }

    #[test]
    fn a_misheard_name_is_written_the_way_the_user_taught_it() {
        let words = [word("SayFlex", "сей флекс, сэйфлекс, say flex")];
        assert_eq!(
            apply(
                &words,
                "Открой Сей-Флекс, потом сэйфлекс. Say  flex is open, SAYFLEX!"
            ),
            "Открой SayFlex, потом SayFlex. SayFlex is open, SayFlex!"
        );
    }

    #[test]
    fn only_whole_words_are_replaced() {
        let words = [word("Kit", "кит")];
        assert_eq!(
            apply(&words, "китайский кит, скит и kitchen"),
            "китайский Kit, скит и kitchen"
        );
    }

    #[test]
    fn yo_and_ye_are_the_same_letter_when_matching() {
        assert_eq!(
            apply(&[word("Алёна", "олёна")], "Олена и алена пришли."),
            "Алёна и Алёна пришли."
        );
    }

    #[test]
    fn the_longest_phrase_wins_and_nothing_is_replaced_twice() {
        let words = [
            word("NYC", "new york"),
            word("The Times", "new york times"),
            word("Newark", "nyc"),
        ];
        assert_eq!(
            apply(&words, "I read New York Times in New York."),
            "I read The Times in NYC."
        );
    }

    #[test]
    fn a_lowercase_phrase_keeps_the_capital_of_its_sentence() {
        let words = [word("скоро вернусь", "брб"), word("npm", "эн пи эм")];
        assert_eq!(
            apply(
                &words,
                "Брб. «Брб», сказал он. Запусти NPM и эн пи эм, брб."
            ),
            "Скоро вернусь. «Скоро вернусь», сказал он. Запусти npm и npm, скоро вернусь."
        );
    }

    #[test]
    fn languages_without_spaces_are_matched_inside_a_sentence() {
        assert_eq!(
            apply(&[word("SayFlex", "赛弗莱克斯")], "我用赛弗莱克斯写"),
            "我用SayFlex写"
        );
        assert_eq!(
            apply(&[word("SayFlex", "세이플렉스")], "세이플렉스를 열어"),
            "SayFlex를 열어"
        );
    }

    #[test]
    fn a_text_without_taught_words_stays_untouched() {
        let text = "  Строка\nи ещё – одна…  ";
        assert_eq!(apply(&[], text), text);
        assert_eq!(apply(&[word("SayFlex", "")], text), text);
    }

    #[test]
    fn entries_are_cleaned_before_they_are_stored() {
        assert_eq!(normalized("  ", "что-то"), None);
        assert_eq!(
            word("  Say\nFlex ", " сей флекс ,, Сей-флекс; -- ;сэйфлекс"),
            DictationWord {
                written: "Say Flex".into(),
                heard: vec!["сей флекс".into(), "сэйфлекс".into()],
            }
        );
        let twice = [word("Qwen", "квен"), word("Qwen", "")];
        assert_eq!(normalized_list(&twice), twice[..1]);
    }

    #[test]
    fn the_recognition_hint_lists_names_and_stays_short() {
        assert_eq!(recognition_hint(&[]), None);
        let phrase = "a phrase that is much longer than any name could be";
        assert_eq!(
            recognition_hint(&[
                word("SayFlex", "сей флекс"),
                word(phrase, "x"),
                word("Qwen", "")
            ]),
            Some("SayFlex, Qwen.".into())
        );
        let many = (0..200)
            .map(|index| word(&format!("Название{index}"), ""))
            .collect::<Vec<_>>();
        let hint = recognition_hint(&many).expect("a hint");
        assert!(hint.chars().count() <= MAX_HINT_CHARS);
        assert!(hint.starts_with("Название0, Название1,"));
    }
}
