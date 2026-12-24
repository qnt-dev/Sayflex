//! Takes hesitations and filler phrases out of a finished dictation.
//!
//! The rules depend on the language: "um" is a hesitation in English and a
//! preposition in German. A phrase is a filler only when the recognizer set it
//! off with punctuation, because "like" and "короче" are ordinary words too.

use rust_protocol::FillerCleanup;

struct Language {
    /// Hesitations that are never a word of this language. Every letter may be
    /// drawn out, so "umm" also covers "ummm" and "u-umm".
    sounds: &'static [&'static str],
    /// Sounds that can also be a word: only between punctuation marks.
    unsure_sounds: &'static [&'static str],
    /// Only between punctuation marks, and only at [`FillerCleanup::Phrases`].
    phrases: &'static [&'static str],
    /// Words that need the comma before them, whatever stood in between.
    after_comma: &'static [&'static str],
}

const RUSSIAN: Language = Language {
    // Two letters "м" are millimetres, and "ее" may be the Russian "её".
    sounds: &["ээ", "ммм", "ээм", "эмм"],
    unsure_sounds: &["э", "эм", "м", "аа"],
    phrases: &[
        "ну",
        "ну вот",
        "вот",
        "как бы",
        "типа",
        "типа того",
        "короче",
        "короче говоря",
        "так сказать",
        "это самое",
        "значит",
        "скажем так",
        "как его",
        "в общем",
        "в принципе",
        "понимаешь",
        "понимаете",
        "знаешь",
        "знаете",
        "так",
    ],
    after_comma: &[
        "что",
        "чтобы",
        "но",
        "а",
        "если",
        "когда",
        "потому",
        "поэтому",
        "который",
        "которая",
        "которое",
        "которые",
        "которого",
        "которой",
        "которых",
        "где",
        "куда",
        "хотя",
        "пока",
        "зачем",
        "почему",
        "то",
    ],
};

const UKRAINIAN: Language = Language {
    sounds: &["еее", "ммм", "еем", "емм"],
    unsure_sounds: &["е", "ем", "м", "аа"],
    phrases: &[
        "ну",
        "ну от",
        "от",
        "типу",
        "як би",
        "коротше",
        "так би мовити",
        "значить",
        "скажімо так",
        "знаєш",
        "знаєте",
        "розумієш",
        "розумієте",
        "в принципі",
    ],
    after_comma: &[
        "що", "щоб", "але", "а", "якщо", "коли", "бо", "тому", "який", "яка", "яке", "які", "де",
        "хоча", "поки", "чому", "то",
    ],
};

const ENGLISH: Language = Language {
    sounds: &["um", "uh", "uhm", "erm"],
    unsure_sounds: &["er", "ah", "mmm"],
    phrases: &[
        "you know",
        "i mean",
        "like",
        "basically",
        "sort of",
        "kind of",
        "well",
        "you see",
    ],
    after_comma: &["but", "and", "so", "which", "who", "because", "or", "then"],
};

const GERMAN: Language = Language {
    sounds: &["äh", "ähm", "öh", "öhm"],
    unsure_sounds: &["mmm", "hmm"],
    phrases: &[
        "also",
        "halt",
        "sozusagen",
        "quasi",
        "na ja",
        "naja",
        "weißt du",
        "sag mal",
    ],
    after_comma: &[
        "dass", "aber", "weil", "wenn", "der", "die", "das", "ob", "sondern", "damit", "obwohl",
        "denn", "wo", "wie",
    ],
};

const FRENCH: Language = Language {
    sounds: &["euh", "heu", "euhm"],
    unsure_sounds: &["hum", "mmm"],
    phrases: &[
        "du coup",
        "tu vois",
        "vous voyez",
        "quoi",
        "genre",
        "bah",
        "ben",
    ],
    after_comma: &["mais", "donc", "car", "qui", "ou", "parce", "puis"],
};

const SPANISH: Language = Language {
    sounds: &["ehm", "eeh", "emm"],
    unsure_sounds: &["eh", "em", "mmm"],
    phrases: &["o sea", "pues", "digamos", "sabes"],
    after_comma: &["pero", "porque", "que", "aunque", "sino", "si", "cuando"],
};

const ITALIAN: Language = Language {
    sounds: &["ehm", "uhm", "eehm"],
    unsure_sounds: &["eh", "mmm"],
    phrases: &[
        "cioè",
        "allora",
        "diciamo",
        "insomma",
        "tipo",
        "praticamente",
        "sai",
        "ecco",
    ],
    after_comma: &["ma", "perché", "che", "però", "quindi", "se", "quando"],
};

const PORTUGUESE: Language = Language {
    sounds: &["ehm", "ééé", "hmm", "ahn"],
    unsure_sounds: &["hum", "hã", "éé"],
    phrases: &["tipo", "né", "tipo assim", "sabe", "quer dizer", "digamos"],
    after_comma: &["mas", "porque", "que", "se", "quando", "embora", "e"],
};

const KOREAN: Language = Language {
    sounds: &["으음", "음음", "어어"],
    unsure_sounds: &["음", "어", "에"],
    phrases: &["그러니까", "뭐랄까", "있잖아", "있잖아요"],
    after_comma: &[],
};

/// When the service named no language, the script is the only evidence. The
/// Latin list holds sounds that are no word in any of the languages above.
const UNKNOWN_LATIN: Language = Language {
    sounds: &["umm", "uhm", "ähm", "euh", "ehm", "erm"],
    unsure_sounds: &[],
    phrases: &[],
    after_comma: &[],
};

fn rules(language: &str, text: &str) -> &'static Language {
    let primary = language.split(['-', '_']).next().unwrap_or_default();
    match primary.to_ascii_lowercase().as_str() {
        "ru" => &RUSSIAN,
        "uk" => &UKRAINIAN,
        "en" => &ENGLISH,
        "de" => &GERMAN,
        "fr" => &FRENCH,
        "es" => &SPANISH,
        "it" => &ITALIAN,
        "pt" => &PORTUGUESE,
        "ko" => &KOREAN,
        "" | "und" | "auto"
            if text
                .chars()
                .any(|c| matches!(c, 'э' | 'Э' | 'ы' | 'Ы' | 'ъ' | 'Ъ')) =>
        {
            &RUSSIAN
        }
        "" | "und" | "auto"
            if text
                .chars()
                .any(|c| matches!(c, 'і' | 'ї' | 'є' | 'І' | 'Ї' | 'Є')) =>
        {
            &UKRAINIAN
        }
        // Parakeet names no language. A short Russian text often has none of
        // the letters above.
        "" | "und" | "auto" if text.chars().any(|c| matches!(c, 'а'..='я' | 'А'..='Я')) => {
            &RUSSIAN
        }
        _ => &UNKNOWN_LATIN,
    }
}

/// The text without fillers. A dictation that holds nothing else is kept.
#[must_use]
pub fn clean(text: &str, language: &str, level: FillerCleanup) -> String {
    clean_part(text, language, level, None).unwrap_or_else(|| text.to_owned())
}

/// One part of a longer text without fillers. `before` is the last character
/// of the part before it: a word that goes on with a sentence does not begin
/// one. `None` when nothing but fillers is left.
#[must_use]
pub fn clean_part(
    text: &str,
    language: &str,
    level: FillerCleanup,
    before: Option<char>,
) -> Option<String> {
    if level == FillerCleanup::Off {
        return Some(text.to_owned());
    }
    let after_mark = before.is_none_or(is_mark);
    let rules = rules(language, text);
    let source: Vec<char> = text.chars().collect();
    let mut output: Vec<char> = Vec::with_capacity(source.len());
    let mut index = 0;
    let mut changed = false;
    while index < source.len() {
        if starts_word(&source, index)
            && let Some(end) = filler_end(
                &source,
                index,
                follows_mark(&output, after_mark),
                rules,
                level,
            )
            && !fills_quotation(&source, index, end)
        {
            changed = true;
            index = close_gap(&source, &mut output, (index, end), after_mark, rules, level);
        } else {
            output.push(source[index]);
            index += 1;
        }
    }
    if !changed {
        return Some(text.to_owned());
    }
    let cleaned: String = output.into_iter().collect();
    cleaned
        .chars()
        .any(char::is_alphanumeric)
        .then(|| cleaned.trim().to_owned())
}

/// Whether the last of these characters opens a quotation or a bracket. Some
/// marks close one in another language, so the place decides about them.
fn opens(text: &[char]) -> bool {
    let Some((last, before)) = text.split_last() else {
        return false;
    };
    matches!(last, '«' | '„' | '(' | '[' | '{' | '¿' | '¡')
        || (matches!(last, '"' | '“' | '‘' | '»' | '\'')
            && before.last().is_none_or(|before| before.is_whitespace()))
}

/// `"Um," he said`: the quotation would be empty.
fn fills_quotation(source: &[char], start: usize, end: usize) -> bool {
    opens(&source[..start])
        && source[end..]
            .iter()
            .find(|character| !is_mark(**character) && **character != ' ')
            .is_none_or(|character| {
                matches!(
                    character,
                    '»' | '«' | '“' | '”' | '’' | '"' | '\'' | ')' | ']' | '}'
                )
            })
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '\'' | '’')
}

fn is_joiner(character: char) -> bool {
    matches!(character, '-' | '\u{2010}' | '\u{2011}')
}

fn starts_word(source: &[char], index: usize) -> bool {
    is_word_character(source[index])
        && index
            .checked_sub(1)
            .is_none_or(|before| !is_word_character(source[before]) && !is_joiner(source[before]))
}

/// The end of a word together with the parts a hyphen joins to it.
fn word_end(source: &[char], start: usize) -> usize {
    let mut end = start;
    while end < source.len()
        && (is_word_character(source[end])
            || (is_joiner(source[end])
                && end > start
                && source.get(end + 1).copied().is_some_and(is_word_character)))
    {
        end += 1;
    }
    end
}

fn filler_end(
    source: &[char],
    start: usize,
    follows_mark: bool,
    rules: &Language,
    level: FillerCleanup,
) -> Option<usize> {
    let end = word_end(source, start);
    let word = &source[start..end];
    let abbreviation = word.len() > 1 && word.iter().all(|character| character.is_uppercase());
    if !abbreviation {
        // "Э-э-эм" is one sound.
        let sound: String = word
            .iter()
            .filter(|character| !is_joiner(**character))
            .flat_map(|character| character.to_lowercase())
            .collect();
        let is_one_of = |known: &[&str]| known.iter().any(|known| covers(known, &sound));
        if is_one_of(rules.sounds)
            || (follows_mark && precedes_mark(source, end) && is_one_of(rules.unsure_sounds))
        {
            return Some(end);
        }
    }
    if level != FillerCleanup::Phrases || !follows_mark {
        return None;
    }
    let begins_sentence = source[..start]
        .iter()
        .rev()
        .find(|character| **character != ' ')
        .is_none_or(|character| is_sentence_end(*character));
    rules
        .phrases
        .iter()
        .filter_map(|phrase| phrase_end(source, start, phrase))
        .filter(|end| precedes_mark(source, *end))
        // "Типа того." can be the whole answer.
        .filter(|end| !begins_sentence || !ends_sentence(source, *end))
        .max()
}

/// Whether `sound` only draws out letters of the known hesitation.
fn covers(known: &str, sound: &str) -> bool {
    let runs = |text: &str| {
        let mut runs: Vec<(char, usize)> = Vec::new();
        for letter in text.chars() {
            match runs.last_mut() {
                Some((last, count)) if *last == letter => *count += 1,
                _ => runs.push((letter, 1)),
            }
        }
        runs
    };
    let (known, sound) = (runs(known), runs(sound));
    known.len() == sound.len()
        && known
            .iter()
            .zip(&sound)
            .all(|((expected, least), (letter, count))| expected == letter && count >= least)
}

fn phrase_end(source: &[char], start: usize, phrase: &str) -> Option<usize> {
    let mut index = start;
    for (position, word) in phrase.split(' ').enumerate() {
        if position > 0 {
            let spaces = source[index..]
                .iter()
                .take_while(|character| **character == ' ')
                .count();
            if spaces == 0 {
                return None;
            }
            index += spaces;
        }
        let end = word_end(source, index);
        let same = source[index..end]
            .iter()
            .flat_map(|character| character.to_lowercase())
            .eq(word.chars());
        if !same {
            return None;
        }
        index = end;
    }
    Some(index)
}

fn is_sentence_end(character: char) -> bool {
    matches!(character, '.' | '!' | '?' | '…' | '\n' | ':')
}

fn is_mark(character: char) -> bool {
    is_sentence_end(character) || matches!(character, ',' | ';' | '—' | '–')
}

/// Whether the text so far ends with a mark. `at_start` answers for no text.
fn follows_mark(output: &[char], at_start: bool) -> bool {
    output
        .iter()
        .rev()
        .find(|character| **character != ' ')
        .map_or(at_start, |character| is_mark(*character))
}

/// The next word as the beginning of a sentence. A name such as "iPhone" keeps
/// its own spelling.
fn begin_sentence(source: &[char], next: usize, output: &mut Vec<char>) -> usize {
    let word = &source[next..word_end(source, next)];
    match word.first() {
        Some(first) if first.is_lowercase() && !word.iter().any(|letter| letter.is_uppercase()) => {
            output.extend(first.to_uppercase());
            next + 1
        }
        _ => next,
    }
}

fn next_visible(source: &[char], from: usize) -> Option<char> {
    source[from..]
        .iter()
        .copied()
        .find(|character| *character != ' ')
}

fn precedes_mark(source: &[char], end: usize) -> bool {
    next_visible(source, end).is_none_or(|character| is_mark(character) && character != '?')
}

fn ends_sentence(source: &[char], end: usize) -> bool {
    next_visible(source, end).is_none_or(is_sentence_end)
}

/// Joins the text around a removed filler and returns where reading goes on.
/// Fillers often come in a row, and the row leaves one gap.
fn close_gap(
    source: &[char],
    output: &mut Vec<char>,
    (start, mut end): (usize, usize),
    after_mark: bool,
    rules: &Language,
    level: FillerCleanup,
) -> usize {
    let skip = |from: usize, skipped: fn(char) -> bool| {
        from + source[from..]
            .iter()
            .take_while(|character| skipped(**character))
            .count()
    };
    let follows = follows_mark(output, after_mark);
    // "Не знаю, э-э. Эм, может быть." holds two sentences.
    let mut sentence_ended = None;
    let (marks, next) = loop {
        let mark = skip(end, |character| character == ' ');
        let after = skip(mark, |character| {
            matches!(character, ',' | ';' | '—' | '–' | '…' | '.' | '!')
        });
        let next = skip(after, |character| character == ' ');
        let marks = &source[mark..after];
        let another = (next < source.len() && starts_word(source, next))
            .then(|| filler_end(source, next, follows || !marks.is_empty(), rules, level))
            .flatten();
        match another {
            Some(another) => {
                if marks.contains(&'!') {
                    sentence_ended = Some('!');
                } else if marks.iter().any(|mark| matches!(mark, '.' | '…'))
                    && source[next].is_uppercase()
                {
                    sentence_ended = sentence_ended.or(Some('.'));
                }
                end = another;
            }
            None => break (marks, next),
        }
    };
    while output.last() == Some(&' ') {
        output.pop();
    }
    let following = source.get(next).copied();

    let opened = opens(output);
    if opened || output.last().copied().is_none_or(is_sentence_end) {
        if !opened && following.is_some() && output.last().is_some_and(|last| *last != '\n') {
            output.push(' ');
        }
        return if source[start].is_uppercase() {
            begin_sentence(source, next, output)
        } else {
            next
        };
    }

    let before = output
        .last()
        .copied()
        .filter(|last| matches!(last, ',' | ';' | '—' | '–'));
    while output
        .last()
        .is_some_and(|last| matches!(last, ',' | ';' | '—' | '–' | ' '))
    {
        output.pop();
    }
    if let Some(mark) = sentence_ended.filter(|_| !output.is_empty()) {
        output.push(mark);
        // "I can't, um. Uh? Maybe." has a second end after the removed words.
        let mut next = next;
        while source.get(next).is_some_and(|&first| {
            first == ' ' || (is_mark(first) && !matches!(first, '\n' | '—' | '–'))
        }) {
            next += 1;
        }
        if source
            .get(next)
            .is_none_or(|&first| matches!(first, '\n' | ')' | ']' | '}' | '»' | '”'))
        {
            return next;
        }
        output.push(' ');
        return begin_sentence(source, next, output);
    }
    if marks.contains(&'!') {
        output.push('!');
    } else if marks.iter().any(|mark| matches!(mark, '.' | '…'))
        && following.is_none_or(|first| !first.is_lowercase())
    {
        // "Не знаю, э-э." keeps the end of its sentence. An ellipsis before a
        // small letter was only the pause.
        output.push('.');
    } else if following.is_some_and(|first| !is_sentence_end(first)) {
        let after = marks
            .first()
            .copied()
            .filter(|mark| matches!(mark, ',' | ';' | '—' | '–'));
        let pause = marks.iter().any(|mark| matches!(mark, '.' | '…'));
        let kept = match (before, after) {
            (Some(','), None) if pause => comma_if_needed(source, next, rules),
            // Two commas only set the filler off, unless the next word needs one.
            (Some(','), Some(',')) => comma_if_needed(source, next, rules),
            (Some('—' | '–'), Some('—' | '–')) => None,
            (Some(','), Some(stronger)) => Some(stronger),
            (before, after) => before.or(after),
        };
        match kept {
            Some(dash @ ('—' | '–')) => output.extend([' ', dash]),
            Some(mark) => output.push(mark),
            None => {}
        }
    }
    if following.is_some_and(|first| !matches!(first, '\n' | '?' | ':' | '.' | '!' | '…')) {
        output.push(' ');
    }
    next
}

fn comma_if_needed(source: &[char], next: usize, rules: &Language) -> Option<char> {
    let word = source[next..word_end(source, next)]
        .iter()
        .flat_map(|character| character.to_lowercase())
        .collect::<String>();
    rules.after_comma.contains(&word.as_str()).then_some(',')
}

#[cfg(test)]
mod tests {
    use rust_protocol::FillerCleanup::{self, Off, Phrases, Sounds};

    use super::{clean, clean_part};

    fn check(language: &str, level: FillerCleanup, cases: &[(&str, &str)]) {
        for (spoken, written) in cases {
            assert_eq!(clean(spoken, language, level), *written, "{spoken}");
        }
    }

    #[test]
    fn hesitations_disappear_together_with_their_commas() {
        check(
            "ru",
            Sounds,
            &[
                ("Э-э, давай завтра.", "Давай завтра."),
                ("Я, э-э-э, думаю над этим.", "Я думаю над этим."),
                ("Я ммм думаю.", "Я думаю."),
                (
                    "Мы пришли, эм, но никого не было.",
                    "Мы пришли, но никого не было.",
                ),
                ("Я не знаю, э-э.", "Я не знаю."),
                ("Не знаю... Эммм... Может быть.", "Не знаю... Может быть."),
                ("Ну, я, эээ... подумаю.", "Ну, я подумаю."),
                (
                    "Первая строка.\nЭ, вторая строка.",
                    "Первая строка.\nВторая строка.",
                ),
                ("Правда, э-э?", "Правда?"),
                ("Не знаю, э-э... Может быть.", "Не знаю. Может быть."),
                ("Когда он пришёл эээ, мы ушли.", "Когда он пришёл, мы ушли."),
                ("Это – э-э, хороший дом.", "Это – хороший дом."),
                ("Э-э-э эээ давай.", "Давай."),
            ],
        );
        check(
            "en",
            Sounds,
            &[
                ("Um, let's go.", "Let's go."),
                ("I, uh, think so.", "I think so."),
                ("It works, umm, but slowly.", "It works, but slowly."),
                ("We need uhhh two of them.", "We need two of them."),
            ],
        );
    }

    #[test]
    fn a_hesitation_in_one_language_is_a_word_in_another() {
        check(
            "de",
            Phrases,
            &[
                (
                    "Wir treffen uns um acht, er kommt auch.",
                    "Wir treffen uns um acht, er kommt auch.",
                ),
                ("Ähm, wir treffen uns um acht.", "Wir treffen uns um acht."),
            ],
        );
        check("pt", Phrases, &[("É um teste.", "É um teste.")]);
        // An unnamed language keeps everything that could be a word.
        check(
            "und",
            Phrases,
            &[("Um teste, um dois.", "Um teste, um dois.")],
        );
        check("", Sounds, &[("Э-э, это тест.", "Это тест.")]);
        check(
            "und",
            Phrases,
            &[("Короче, завтра не приеду.", "Завтра не приеду.")],
        );
    }

    #[test]
    fn words_that_only_look_like_a_hesitation_stay() {
        check(
            "ru",
            Phrases,
            &[
                ("Буква э стоит в конце.", "Буква э стоит в конце."),
                ("Он живёт в доме 5 м от нас.", "Он живёт в доме 5 м от нас."),
                ("Длина 5 м, ширина 3 м.", "Длина 5 м, ширина 3 м."),
                ("Толщина 5 мм или пять мм.", "Толщина 5 мм или пять мм."),
                ("Готово? Типа того.", "Готово? Типа того."),
                ("Ну?", "Ну?"),
                ("Эммануил купил эмаль.", "Эммануил купил эмаль."),
                ("Сделай короче.", "Сделай короче."),
                (
                    "Вот так, как бы это сказать.",
                    "Вот так, как бы это сказать.",
                ),
                ("Так что, пойдём?", "Так что, пойдём?"),
            ],
        );
        check(
            "en",
            Phrases,
            &[
                ("I like it, you know that.", "I like it, you know that."),
                ("The human error, um.", "The human error."),
                ("Well done, and so on.", "Well done, and so on."),
                (
                    "He studies at UM in Michigan.",
                    "He studies at UM in Michigan.",
                ),
            ],
        );
    }

    #[test]
    fn phrases_go_only_at_their_own_level_and_only_between_marks() {
        let text = "Ну, давай, как бы, посмотрим, типа, что там.";
        check("ru", Sounds, &[(text, text)]);
        check(
            "ru",
            Phrases,
            &[
                (text, "Давай посмотрим, что там."),
                ("Короче говоря, всё готово.", "Всё готово."),
                ("Ну, э-э, короче, поехали!", "Поехали!"),
                ("Я, э-э, короче, думаю.", "Я думаю."),
                ("Всё готово, короче.", "Всё готово."),
            ],
        );
        check(
            "en",
            Phrases,
            &[(
                "It is, you know, fine. I mean, really.",
                "It is fine. Really.",
            )],
        );
    }

    #[test]
    fn a_row_of_fillers_does_not_join_two_sentences() {
        check(
            "ru",
            Sounds,
            &[
                ("Я не знаю, э-э. Эм, может быть.", "Я не знаю. Может быть."),
                ("Стой, э-э! Эм, подожди.", "Стой! Подожди."),
                ("Я думаю, э-э… э-э, да.", "Я думаю да."),
                ("Не знаю, э-э. Эм.", "Не знаю."),
            ],
        );
        check(
            "ru",
            Phrases,
            &[("Я тут, э-э. Короче, пошли.", "Я тут. Пошли.")],
        );
        check(
            "en",
            Sounds,
            &[
                ("I can't, um. Uh, maybe.", "I can't. Maybe."),
                ("I can't, um. Uh? Maybe.", "I can't. Maybe."),
                ("(I can't, um. Uh) ok", "(I can't.) ok"),
            ],
        );
    }

    #[test]
    fn a_filler_after_an_opening_mark_leaves_no_comma() {
        check(
            "ru",
            Sounds,
            &[
                ("Он сказал: «Э-э, привет».", "Он сказал: «Привет»."),
                ("Это (э-э, наверное) он.", "Это (наверное) он."),
            ],
        );
        check(
            "en",
            Sounds,
            &[
                ("She said \"um, yes\".", "She said \"yes\"."),
                ("\"Um,\" he said.", "\"Um,\" he said."),
                ("Um, iPhone sales grew.", "iPhone sales grew."),
            ],
        );
    }

    #[test]
    fn a_part_that_goes_on_with_a_sentence_keeps_its_first_word() {
        let part = |text, before| clean_part(text, "en", Phrases, before);
        assert_eq!(
            part(" like, a hundred.", Some('s')).unwrap(),
            " like, a hundred."
        );
        assert_eq!(
            part(" I mean, a hundred.", Some('.')).unwrap(),
            "A hundred."
        );
        assert_eq!(part(" um, a hundred.", Some('s')).unwrap(), "a hundred.");
        assert_eq!(part("Um.", None), None);
        assert_eq!(clean("Ну, э-э, это он.", "auto", Sounds), "Ну это он.");
    }

    #[test]
    fn nothing_is_touched_when_there_is_nothing_to_clean() {
        let text = "  Первая строка\nи вторая – тоже…  ";
        assert_eq!(clean(text, "ru", Phrases), text);
        assert_eq!(clean("Э-э, да.", "ru", Off), "Э-э, да.");
        // A dictation of nothing but a hesitation still arrives.
        assert_eq!(clean("Э-э...", "ru", Sounds), "Э-э...");
        assert_eq!(clean("", "ru", Sounds), "");
    }
}
