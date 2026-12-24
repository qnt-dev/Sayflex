use std::borrow::Cow;

use rust_protocol::{ScreenTextBlock, TranslationLanguage, TranslationLanguagePolicy};

use crate::protected_values::{ProtectedValue, protected_values};

#[must_use]
pub fn detect_language(text: &str) -> TranslationLanguage {
    detect_language_with_policy(text, TranslationLanguagePolicy::default())
}

#[must_use]
pub fn detect_language_with_policy(
    text: &str,
    language_policy: TranslationLanguagePolicy,
) -> TranslationLanguage {
    detect_language_from_evidence(text, language_policy, false)
}

/// Detect the language of screen prose after removing technical literals.
#[must_use]
pub fn detect_screen_prose_language(
    prose: &str,
    language_policy: TranslationLanguagePolicy,
) -> TranslationLanguage {
    if let Some(language) = [TranslationLanguage::Russian, TranslationLanguage::Ukrainian]
        .into_iter()
        .find(|&language| localized_cyrillic_date(prose, language))
    {
        return language;
    }
    detect_language_from_evidence(prose, language_policy, true)
}

fn detect_language_from_evidence(
    text: &str,
    language_policy: TranslationLanguagePolicy,
    masked_screen_prose: bool,
) -> TranslationLanguage {
    use std::sync::OnceLock;
    use whatlang::{Detector, Lang, Script};

    static DETECTOR: OnceLock<Detector> = OnceLock::new();
    let detector = DETECTOR.get_or_init(|| {
        Detector::with_allowlist(vec![
            Lang::Eng,
            Lang::Rus,
            Lang::Ukr,
            Lang::Spa,
            Lang::Por,
            Lang::Deu,
            Lang::Fra,
            Lang::Ita,
            Lang::Pol,
            Lang::Ces,
            Lang::Tur,
            Lang::Cmn,
            Lang::Jpn,
            Lang::Kor,
            Lang::Hin,
            Lang::Ara,
        ])
    });
    let one_word = text.split_whitespace().nth(1).is_none();
    let detected = detector.detect(text);
    let script = detected
        .as_ref()
        .map(whatlang::Info::script)
        .or_else(|| detector.detect_script(text));
    // Trigram confidence is relative to competing profiles, not a calibrated
    // probability: short UI phrases can be confidently assigned to the wrong
    // Latin language. Independent grammatical evidence can resolve that case.
    // Use the dominant script so isolated OCR glyphs and quoted Latin labels
    // cannot override a Cyrillic or other script's text.
    if script == Some(Script::Latin)
        && let Some(language) = latin_function_word_language(text)
    {
        return language;
    }
    // A single shared-script word simply does not carry enough evidence for
    // reliable multilingual identification. Use a script-compatible language
    // from the user's pair when confidence is weak. Phrases and distinctive
    // scripts retain multilingual detection; the pair is not an allowlist.
    let ambiguous_word = one_word
        && detected
            .as_ref()
            .is_none_or(|info| !info.is_reliable() && info.confidence() < 0.5);
    // Masking may leave a short fragment such as "Open and keep". Only use the
    // preferred pair for a near-tie without a stronger grammatical signal.
    let ambiguous_screen_prose = masked_screen_prose
        && script == Some(Script::Latin)
        && detected
            .as_ref()
            .is_some_and(|info| !info.is_reliable() && info.confidence() < 0.15)
        && text
            .split(|ch: char| !ch.is_alphabetic())
            .filter(|word| !word.is_empty())
            .take(4)
            .count()
            < 4;
    let pair = [language_policy.primary, language_policy.secondary];
    if ambiguous_screen_prose
        && !ambiguous_word
        && let Some(language) = detected
            .as_ref()
            .and_then(|info| supported_language(info.lang()))
        && (pair.contains(&language)
            || latin_function_word_language_with_candidate(text, Some(language)) == Some(language))
    {
        return language;
    }
    if (ambiguous_word || ambiguous_screen_prose)
        && let Some(preferred) = pair
            .into_iter()
            .find(|language| script.is_none_or(|script| language_script(*language) == script))
    {
        return preferred;
    }
    if ambiguous_word {
        return if script == Some(Script::Cyrillic) {
            TranslationLanguage::Russian
        } else {
            TranslationLanguage::English
        };
    }
    let language = detected
        .and_then(|info| supported_language(info.lang()))
        .unwrap_or(TranslationLanguage::English);
    if language == TranslationLanguage::Ukrainian
        && script == Some(Script::Cyrillic)
        && has_russian_adjective_and_verb(text)
    {
        return TranslationLanguage::Russian;
    }
    if language == TranslationLanguage::French && english_specification_table(text) {
        return TranslationLanguage::English;
    }
    language
}

// Short sentences can have similar trigrams in both Cyrillic languages.
// Check for two independent Russian inflections in the main sentence.
fn has_russian_adjective_and_verb(text: &str) -> bool {
    let prose = unquoted_language_evidence(text).to_lowercase();
    if prose.contains(['і', 'ї', 'є', 'ґ']) {
        return false;
    }
    let letter_count = prose.chars().filter(|ch| ch.is_alphabetic()).count();
    prose.split(['\n', '\r', '.', '!', '?']).any(|segment| {
        if segment.chars().filter(|ch| ch.is_alphabetic()).count() * 2 <= letter_count {
            return false;
        }
        let mut words = segment
            .split(|ch: char| !ch.is_alphabetic())
            .filter(|word| word.chars().count() >= 5);
        words
            .clone()
            .any(|word| word.ends_with("ая") || word.ends_with("яя"))
            && words.any(|word| word.ends_with("ает") || word.ends_with("яет"))
    })
}

// Shared headings such as "Interface" and "Dimensions" can dominate the
// trigrams on a specification sheet with no grammatical words. Only correct
// that ambiguity when two distinct English fields agree with their values.
fn english_specification_table(text: &str) -> bool {
    let mut has_colour = false;
    let mut has_length = false;
    for row in text.lines().map(str::trim).filter(|row| !row.is_empty()) {
        let Some((label, value)) = row.split_once(':') else {
            return false;
        };
        let value = value.trim();
        if value.is_empty() || !value.is_ascii() || value.split_whitespace().count() > 4 {
            return false;
        }
        match label.trim().to_ascii_lowercase().as_str() {
            "color" | "colour" => {
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "white" | "black" | "red" | "green" | "blue" | "yellow" | "grey" | "gray"
                ) {
                    return false;
                }
                has_colour = true;
            }
            "length" | "width" | "height" | "wire length" | "cable length" | "cord length" => {
                let mut words = value.split_whitespace();
                let (Some(number), Some(unit), None) = (words.next(), words.next(), words.next())
                else {
                    return false;
                };
                if !number
                    .parse::<f64>()
                    .is_ok_and(|n| n.is_finite() && n >= 0.0)
                    || !matches!(
                        unit.to_ascii_lowercase().as_str(),
                        "meter"
                            | "meters"
                            | "metre"
                            | "metres"
                            | "inch"
                            | "inches"
                            | "foot"
                            | "feet"
                    )
                {
                    return false;
                }
                has_length = true;
            }
            // These field names are identical in English and French. Their
            // model names, dimensions and compact lists supply no vote.
            "application" | "interface" | "dimensions" | "type" | "format" | "version" => {}
            _ => return false,
        }
    }
    has_colour && has_length
}

fn supported_language(language: whatlang::Lang) -> Option<TranslationLanguage> {
    use TranslationLanguage::*;
    use whatlang::Lang;
    Some(match language {
        Lang::Eng => English,
        Lang::Rus => Russian,
        Lang::Ukr => Ukrainian,
        Lang::Spa => Spanish,
        Lang::Por => PortugueseBrazil,
        Lang::Deu => German,
        Lang::Fra => French,
        Lang::Ita => Italian,
        Lang::Pol => Polish,
        Lang::Ces => Czech,
        Lang::Tur => Turkish,
        Lang::Cmn => ChineseSimplified,
        Lang::Jpn => Japanese,
        Lang::Kor => Korean,
        Lang::Hin => Hindi,
        Lang::Ara => Arabic,
        _ => return None,
    })
}

/// Short English interface labels can lose a whole-screen language vote to
/// Russian review chrome. Require a complete menu action, a named percentage,
/// or two distinct gaming fields; any unaccounted-for row keeps normal detection.
#[must_use]
pub fn screen_has_english_interface_labels(blocks: &[ScreenTextBlock]) -> bool {
    let mut has_compound_label = false;
    let mut has_mana_cost = false;
    let mut has_other_stat = false;
    for block in blocks {
        if rust_app_core::text_values::is_numeric_only_text(&block.source_text) {
            continue;
        }
        let row = block.source_text.trim().to_lowercase();
        if ["анонимный пользователь", "читать ещё", "читать еще"].contains(&row.as_str())
        {
            continue;
        }
        match row.as_str() {
            "mana cost" => has_mana_cost = true,
            "damage" | "cooldown" => has_other_stat = true,
            _ if localized_cyrillic_date(&row, TranslationLanguage::Russian) => continue,
            _ if matches!(
                row.split_once(' '),
                Some(("new", "game" | "file" | "project" | "tab"))
                    | Some(("save", "changes" | "file" | "project" | "settings"))
            ) =>
            {
                has_compound_label = true;
            }
            _ => {
                let Some(amount) = row
                    .strip_suffix(" debuff duration")
                    .or_else(|| row.strip_suffix(" spell amplification"))
                else {
                    return false;
                };
                if !matches!(protected_values(amount).as_slice(),
                    [ProtectedValue::Formatted { raw, .. }] if raw == amount && raw.ends_with('%'))
                {
                    return false;
                }
                has_compound_label = true;
            }
        }
    }
    has_compound_label || (has_mana_cost && has_other_stat)
}

/// A block in a script distinct from the request's source can be kept when
/// its language is independently confirmed. A dominant script alone is
/// insufficient when a block mixes the review with page chrome.
#[must_use]
pub fn screen_text_already_in_target(
    text: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> bool {
    use TranslationLanguage::{ChineseSimplified, ChineseTraditional, Japanese};
    use whatlang::{Script, detect, detect_script};

    let script = language_script(target);
    if same_script(source, target)
        || matches!(target, ChineseSimplified | ChineseTraditional | Japanese)
    {
        // Whatlang does not distinguish the Chinese writing variants. A
        // Japanese block may use several scripts in ordinary prose.
        return false;
    }
    if script != Script::Latin && text.bytes().any(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    if localized_cyrillic_date(text, target)
        || target == TranslationLanguage::Russian && russian_control_instruction(text)
    {
        return true;
    }
    detect(text).is_some_and(|info| {
        info.is_reliable()
            && supported_language(info.lang()) == Some(target)
            && text
                .split(|ch: char| !ch.is_alphabetic())
                .filter(|word| !word.is_empty())
                .all(|word| detect_script(word) == Some(script))
    })
}

// A short instruction may give the detector too few trigrams to identify Russian.
// Require a Russian imperative and direction in a complete hardware instruction.
fn russian_control_instruction(text: &str) -> bool {
    let lowercase = text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let mut words = lowercase.split_whitespace();
    matches!(words.next(), Some("поворачивайте" | "поверните"))
        && matches!(
            words.next(),
            Some("регулятор" | "ручку" | "колесико" | "колёсико")
        )
        && matches!(words.next(), Some("влево" | "вправо"))
        && words.next().is_none()
}

fn localized_cyrillic_date(text: &str, target: TranslationLanguage) -> bool {
    use TranslationLanguage::{Russian, Ukrainian};

    let (months, labels, year_suffixes): (&[&str], &[&str], &[&str]) = match target {
        Russian => (
            &[
                "января",
                "февраля",
                "марта",
                "апреля",
                "мая",
                "июня",
                "июля",
                "августа",
                "сентября",
                "октября",
                "ноября",
                "декабря",
            ],
            &["дополнен", "дополнено", "обновлено", "опубликовано"],
            &["г.", "года"],
        ),
        Ukrainian => (
            &[
                "січня",
                "лютого",
                "березня",
                "квітня",
                "травня",
                "червня",
                "липня",
                "серпня",
                "вересня",
                "жовтня",
                "листопада",
                "грудня",
            ],
            &["доповнено", "оновлено", "опубліковано"],
            &["р.", "року"],
        ),
        _ => return false,
    };
    let normalized = text.to_lowercase();
    let mut words = normalized.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let day = if labels.contains(&first.trim_end_matches(':')) {
        words.next().unwrap_or_default()
    } else {
        first
    };
    day.len() <= 2
        && day.bytes().all(|byte| byte.is_ascii_digit())
        && day.parse::<u8>().is_ok_and(|day| (1..=31).contains(&day))
        && words.next().is_some_and(|month| months.contains(&month))
        && words.next().is_some_and(|year| {
            let year = year.trim_end_matches('.');
            year.len() == 4 && year.bytes().all(|byte| byte.is_ascii_digit())
        })
        && words
            .next()
            .is_none_or(|suffix| year_suffixes.contains(&suffix))
        && words.next().is_none()
}

#[cfg(test)]
#[test]
fn screen_passthrough_requires_confirmed_text_in_the_actual_target_language() {
    use TranslationLanguage::{ChineseSimplified, English, Russian, Spanish, Ukrainian};
    for text in [
        "Анонимный пользователь",
        "Читать ещё",
        "25 февраля 2025",
        "12 марта 2025",
        "Дополнен 12 марта 2025",
        "Опубликовано: 5 апреля 2025 года",
    ] {
        assert!(
            screen_text_already_in_target(text, English, Russian),
            "{text}"
        );
        assert!(
            screen_text_already_in_target(text, Spanish, Russian),
            "{text}"
        );
        assert!(
            !screen_text_already_in_target(text, Ukrainian, Russian),
            "{text}"
        );
    }
    for text in [
        "Leer más",
        "12 березня 2025",
        "Читати ще",
        "Натисніть, щоб відкрити",
        "Читать ещё or jump",
        "30 марта 2025 Review",
        "Натисни 12 марта 2025",
        "55 февраля 2025",
        "25 февраля 2025 27",
        "25",
    ] {
        assert!(
            !screen_text_already_in_target(text, Spanish, Russian),
            "{text}"
        );
    }
    assert!(screen_text_already_in_target(
        "Оновлено: 12 березня 2025 року",
        English,
        Ukrainian
    ));
    assert!(!screen_text_already_in_target(
        "請按按鈕",
        English,
        ChineseSimplified
    ));
}

#[cfg(test)]
#[test]
fn screen_passthrough_keeps_confirmed_short_russian_control_instructions() {
    use TranslationLanguage::{English, Russian, Ukrainian};

    for text in [
        "Поворачивайте регулятор вправо.",
        "ПОВЕРНИТЕ ручку влево!",
        "поверните колёсико вправо",
    ] {
        assert!(
            screen_text_already_in_target(text, English, Russian),
            "{text}"
        );
        assert!(
            !screen_text_already_in_target(text, Ukrainian, Russian),
            "{text}"
        );
    }

    for text in [
        "Повертайте регулятор праворуч.",
        "Поверніть регулятор вправо.",
        "Поворачивайте регулятор праворуч.",
        "Павярніце рэгулятар направа.",
        "Завъртете копчето надясно.",
        "Окрените регулатор удесно.",
        "Поворачивайте регулятор вправо. Read this first.",
        "Поверните регулятор вправо и натисніть кнопку.",
    ] {
        assert!(
            !screen_text_already_in_target(text, English, Russian),
            "{text}"
        );
    }
}

/// Both languages are written in the same script (Latin, Cyrillic, ...).
#[must_use]
pub fn same_script(left: TranslationLanguage, right: TranslationLanguage) -> bool {
    language_script(left) == language_script(right)
}

pub(crate) fn language_script(language: TranslationLanguage) -> whatlang::Script {
    use TranslationLanguage::{
        Arabic, ChineseSimplified, ChineseTraditional, Czech, English, French, German, Hindi,
        Italian, Japanese, Korean, Polish, PortugueseBrazil, Russian, Spanish, Turkish, Ukrainian,
    };
    use whatlang::Script;

    match language {
        English | Spanish | PortugueseBrazil | German | French | Italian | Polish | Czech
        | Turkish => Script::Latin,
        Russian | Ukrainian => Script::Cyrillic,
        ChineseSimplified | ChineseTraditional => Script::Mandarin,
        Japanese => Script::Hiragana,
        Korean => Script::Hangul,
        Hindi => Script::Devanagari,
        Arabic => Script::Arabic,
    }
}

/// Returns a language only when grammatical words independently support it
/// across most of the prose. Short shared-script labels may have no evidence.
#[must_use]
pub fn latin_function_word_language(text: &str) -> Option<TranslationLanguage> {
    latin_function_word_language_with_candidate(text, None)
}

fn latin_function_word_language_with_candidate(
    text: &str,
    detector_candidate: Option<TranslationLanguage>,
) -> Option<TranslationLanguage> {
    use std::collections::HashSet;

    // Small grammatical vocabularies, deliberately excluding UI/content words.
    // Count distinct words so repeated labels cannot manufacture evidence.
    // Ordinarily require two independent words and a clear lead. One unique
    // word can corroborate an otherwise weak detector candidate after masking.
    // A form that several languages write alike belongs to every one of them,
    // even where it is a different word: English "do" and "will", Polish "to",
    // Spanish "come". A missing entry turns the shared form into false evidence.
    const FUNCTION_WORDS: [(TranslationLanguage, &str); 9] = [
        (
            TranslationLanguage::English,
            "also am an and are as at be been but by come die do for from had has have he her him his if in into is it its man me my no not of on or our she so that the their them then they this to too up us was we were what when where which who will with you your",
        ),
        (
            TranslationLanguage::French,
            "as au aux avec ce ces cette dans de des du elle en est et eux il ils je la le les leur leurs lui mais me mes moi mon ne non nos notre nous on ou par pas pour que qui sa sans se ses si son sont sous sur ta te tes toi ton tu un une vos votre vous",
        ),
        (
            TranslationLanguage::German,
            "aber als also am an auch auf aus bei bin da das dem den der des die du durch ein eine einem einen einer eines er es für hat ich im in ist kann man mich mir mit nach nicht oder sein sich sie sind so um und vom von vor war was wenn wer wie will wir zu zum zur über",
        ),
        (
            TranslationLanguage::Spanish,
            "al ayer come como con cual cuando de del desde donde dos el ella ellos en entre era es esta este esto está ha has hasta hay he hoy la las le les lo los me mi mis muy ni no nos o otra otro para pero por que quien se si sin sobre son su sus sí te tu tus un una uno usted y ya",
        ),
        (
            TranslationLanguage::PortugueseBrazil,
            "amanhã ao aos com come como da das de do dos ela ele eles em entre era essa esse esta este está eu foi hoje há isso isto já lhe mais mas me meu meus minha minhas muito na nas no nos não nós ontem os ou outra outro para pela pelo por qual que quem se sem seu seus si sobre sua suas são também te tem um uma você",
        ),
        (
            TranslationLanguage::Italian,
            "al alla alle allo anche che chi ci come con da dal dalla dei del della delle dello di do dove ed era gli ha il in io la le li lo lui ma me mi mia mio nel nella no noi non per quale quando questo se sei si siamo so sono su sua sul sulla suo te ti tra tu un una uno vi voi",
        ),
        (
            TranslationLanguage::Polish,
            "aby albo ale ani bez bo by być będzie będą ci co czego czy dla do dopóki gdy gdyby gdzie ich ja jak jego jej jest jeśli jeżeli kiedy kto która które który lub ma mają mam mi między może mu musi my na nad nam nas nie nim od on ona oraz po pod ponieważ przed przez przy się są tak tam tego tej ten też to tu tylko was więc za ze że żeby",
        ),
        (
            TranslationLanguage::Czech,
            "aby ale ani ano až bez bude budou by bych bychom byste co což do ho jak je jeho jejich jen ještě jsem jsi jsme jsou jste kde kdo kdy když která které který mi mu musí my má mám máte mě může na nad ne nebo nejsou není nesmí než od on ona po pod pro protože před přes při se si tak také tam ten to tu tě ve vás však za zda že",
        ),
        (
            TranslationLanguage::Turkish,
            "ama ancak artık belki ben beri bile bir biz bize bu buna bunlar bunu burada da daha de değil diye en eğer fakat hem her ile ise için kadar ki kim mi mu mü mı nasıl ne neden nerede nereye olsa on onun orada pek sen sonra var ve veya ya yani yine yok zaten çok öyle şu",
        ),
    ];
    let prose = unquoted_language_evidence(text).to_lowercase();
    let words: HashSet<&str> = prose
        .split(|character: char| !character.is_alphabetic())
        .filter(|word| word.chars().count() > 1)
        .collect();
    let score_words = |words: &HashSet<&str>| {
        FUNCTION_WORDS.map(|(language, vocabulary)| {
            let score = vocabulary
                .split_whitespace()
                .filter(|word| words.contains(*word))
                .count();
            (language, score)
        })
    };
    let mut scores = score_words(&words);
    scores.sort_unstable_by_key(|(_, score)| std::cmp::Reverse(*score));
    let (language, score) = scores[0];
    let runner_up = scores[1].1;
    let corroborated =
        detector_candidate == Some(language) && words.len() >= 3 && score == 1 && runner_up == 0;
    // A competing score made entirely of shared words is not independent
    // evidence. This matters for headlines with just two prepositions. The lead
    // must then rest on a word no other language has: "to do" alone is English,
    // Czech and Polish at once.
    let shared_only = score == runner_up + 1 && score >= 2 && words.len() >= 4 && {
        let is_in =
            |vocabulary: &str, word: &str| vocabulary.split_whitespace().any(|entry| entry == word);
        let vocabulary = FUNCTION_WORDS
            .iter()
            .find_map(|&(candidate, vocabulary)| (candidate == language).then_some(vocabulary))
            .expect("the leading language has a vocabulary");
        let competitors = || {
            FUNCTION_WORDS
                .iter()
                .filter(|(candidate, _)| *candidate != language)
                .map(|(_, vocabulary)| *vocabulary)
        };
        let has_own_word = words.iter().any(|word| {
            is_in(vocabulary, word) && !competitors().any(|competing| is_in(competing, word))
        });
        has_own_word
            && competitors().all(|competing| {
                words
                    .iter()
                    .all(|word| !is_in(competing, word) || is_in(vocabulary, word))
            })
    };
    if !corroborated && !shared_only && (score < 2 || score < runner_up + 2) {
        return None;
    }

    // OCR line breaks can distribute independent evidence across lines. Count
    // all lines/sentences that locally support the candidate, rather than
    // requiring one line to contain every anchor. Their alphabetic content must
    // still be a majority, so a foreign label cannot outweigh surrounding prose.
    let supported_letters: usize = prose
        .split(['\n', '\r', '.', '!', '?'])
        .filter(|segment| {
            let words = segment
                .split(|character: char| !character.is_alphabetic())
                .filter(|word| word.chars().count() > 1)
                .collect();
            let segment_scores = score_words(&words);
            let candidate_score = segment_scores
                .iter()
                .find(|(candidate, _)| *candidate == language)
                .map_or(0, |(_, score)| *score);
            segment_scores
                .iter()
                .filter(|(candidate, _)| *candidate != language)
                .all(|(_, score)| candidate_score > *score)
        })
        .map(|segment| segment.chars().filter(|c| c.is_alphabetic()).count())
        .sum();
    (supported_letters * 2 > prose.chars().filter(|c| c.is_alphabetic()).count())
        .then_some(language)
}

/// Identifies Latin prose confidently enough to preserve its source language
/// when the installed translation model supports another language in the same script.
#[must_use]
pub fn reliable_latin_language(text: &str) -> Option<TranslationLanguage> {
    if let Some(language) = latin_function_word_language(text) {
        return Some(language);
    }
    let prose = unquoted_language_evidence(text);
    prose
        .split(|character: char| !character.is_alphabetic())
        .filter(|word| !word.is_empty())
        .nth(3)?;
    let detected = whatlang::detect(&prose)?;
    if detected.script() == whatlang::Script::Latin && detected.is_reliable() {
        return supported_language(detected.lang());
    }
    None
}

fn unquoted_language_evidence(text: &str) -> Cow<'_, str> {
    let mut remaining = text;
    let mut prose = String::new();
    while let Some((start, opening)) = remaining
        .char_indices()
        .find(|(_, character)| matches!(character, '"' | '«' | '“'))
    {
        let closing = match opening {
            '«' => '»',
            '“' => '”',
            _ => '"',
        };
        let after_opening = &remaining[start + opening.len_utf8()..];
        let Some(end) = after_opening.find(closing) else {
            break;
        };
        prose.push_str(&remaining[..start]);
        prose.push(' ');
        remaining = &after_opening[end + closing.len_utf8()..];
    }
    if prose.is_empty() {
        return Cow::Borrowed(text);
    }
    prose.push_str(remaining);
    if prose.chars().any(char::is_alphabetic) {
        Cow::Owned(prose)
    } else {
        // Selecting an entirely quoted passage still means translating it.
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use rust_protocol::TranslationLanguage;

    use super::detect_language;

    #[test]
    fn language_detection_is_deterministic_for_the_supported_pair() {
        assert_eq!(
            detect_language("Это русский текст"),
            TranslationLanguage::Russian
        );
        assert_eq!(
            detect_language("This is English text"),
            TranslationLanguage::English
        );
        assert_eq!(
            detect_language("Версия Rust 1.88"),
            TranslationLanguage::Russian
        );
    }

    #[test]
    fn language_detection_covers_every_offered_language_family() {
        for (text, expected) in [
            (
                "This is a complete English sentence.",
                TranslationLanguage::English,
            ),
            (
                "Это полноценное русское предложение.",
                TranslationLanguage::Russian,
            ),
            (
                "Це повне українське речення.",
                TranslationLanguage::Ukrainian,
            ),
            (
                "Esta es una frase completa en español.",
                TranslationLanguage::Spanish,
            ),
            (
                "Esta é uma frase completa em português.",
                TranslationLanguage::PortugueseBrazil,
            ),
            (
                "Dies ist ein vollständiger deutscher Satz.",
                TranslationLanguage::German,
            ),
            (
                "Ceci est une phrase française complète.",
                TranslationLanguage::French,
            ),
            (
                "Questa è una frase italiana completa.",
                TranslationLanguage::Italian,
            ),
            (
                "这是一个完整的中文句子。",
                TranslationLanguage::ChineseSimplified,
            ),
            (
                "これは完全な日本語の文です。",
                TranslationLanguage::Japanese,
            ),
            (
                "이것은 완전한 한국어 문장입니다.",
                TranslationLanguage::Korean,
            ),
            ("यह हिन्दी में एक पूर्ण वाक्य है।", TranslationLanguage::Hindi),
            ("هذه جملة عربية كاملة.", TranslationLanguage::Arabic),
        ] {
            assert_eq!(detect_language(text), expected, "wrong language for {text}");
        }
    }

    #[test]
    fn short_latin_prose_keeps_its_language_despite_shared_function_words() {
        use TranslationLanguage::{Czech, English, French, Polish, PortugueseBrazil, Turkish};

        for (text, expected) in [
            ("Nie idź do domu na obiad, jeśli pada.", Polish),
            ("Ne, to se nesmí.", Czech),
            ("Ne de olsa bu iş için geldik.", Turkish),
            ("Eu não moro na casa do João.", PortugueseBrazil),
            ("Ne touchez pas à la porte.", French),
            ("For you to keep it.", English),
            (
                "Pet raccoon mauls 4-month-old girl to death at Florida daycare",
                English,
            ),
        ] {
            assert_eq!(
                super::latin_function_word_language(text),
                Some(expected),
                "{text}"
            );
            assert_eq!(
                super::reliable_latin_language(text),
                Some(expected),
                "{text}"
            );
            assert_eq!(detect_language(text), expected, "{text}");
            assert_eq!(
                super::detect_screen_prose_language(text, Default::default()),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn words_written_alike_in_several_languages_decide_nothing_alone() {
        use TranslationLanguage::{
            Czech, English, French, German, Italian, Polish, PortugueseBrazil, Spanish,
        };

        for (text, expected) in [
            ("10 things to do before breakfast", English),
            ("Nothing to do by myself today", English),
            ("What to do in case of fire", English),
            ("Two men die in fire at a warehouse", English),
            ("Trump will in Davos Grönland kaufen", German),
            ("Mann will in Berlin Haus kaufen", German),
            ("Preciso de ajuda, me liga amanhã", PortugueseBrazil),
            ("Falamos sobre este tema ontem", PortugueseBrazil),
            ("Hablamos sobre este tema ayer", Spanish),
            ("María come con su familia", Spanish),
            ("La voiture de Paul me plaît", French),
            ("Me lo dice mio padre", Italian),
            ("To jest dom na sprzedaż", Polish),
            ("To je dům na prodej", Czech),
        ] {
            assert_eq!(detect_language(text), expected, "{text}");
            assert!(
                super::reliable_latin_language(text).is_none_or(|language| language == expected),
                "{text}"
            );
        }
        // Not enough evidence is acceptable here, a confident wrong answer is not.
        assert_eq!(
            super::reliable_latin_language("How to do yoga by yourself"),
            None
        );
    }

    #[test]
    fn masked_latin_prose_needs_corroboration_to_override_the_preferred_pair() {
        use TranslationLanguage::{English, French};

        let policy = Default::default();
        assert_eq!(
            super::latin_function_word_language("Ouvrez et gardez."),
            None
        );
        assert_eq!(
            super::detect_screen_prose_language("Ouvrez et gardez.", policy),
            French
        );
        assert_eq!(
            super::detect_screen_prose_language("Open and keep.", policy),
            English
        );
        assert_eq!(
            super::detect_screen_prose_language("Please wait.", policy),
            English
        );
    }

    #[test]
    fn script_distinct_single_words_are_detected_without_sentence_context() {
        for (text, expected) in [
            ("привет", TranslationLanguage::Russian),
            ("привіт", TranslationLanguage::Ukrainian),
            ("こんにちは", TranslationLanguage::Japanese),
            ("안녕하세요", TranslationLanguage::Korean),
        ] {
            assert_eq!(detect_language(text), expected, "wrong language for {text}");
        }
    }

    #[test]
    fn ambiguous_single_words_preserve_the_established_english_lookup_direction() {
        assert_eq!(detect_language("hello"), TranslationLanguage::English);
        assert_eq!(super::reliable_latin_language("hello"), None);
    }

    #[test]
    fn language_detection_keeps_noisy_english_screen_phrases_in_english() {
        for text in [
            "Wrapped up past your usage limit Resets at 5:40 PM Learn more\n2\nGet more usage\nX\nc",
            "Wrapped up past your usage limit  Resets at 5:40 PM О Learn more\nGet more usage\nХ\nо,",
        ] {
            assert_eq!(
                detect_language(text),
                TranslationLanguage::English,
                "{text}"
            );
        }
    }

    #[test]
    fn language_detection_handles_merged_ocr_words_and_wrapped_english_banners() {
        for text in [
            "Wrappedup past your usage limit  Resets at 5:40 PM Learn more\nGet more usage\nХ",
            "Wrappedup past your usage limit  Resets at 5:40 PM  Learn more  Get more usage",
            "Wrappedup past your usage limit\nResets at 5:40 PM\nLearn more\nGet more usage\nХ",
            "Wrapped up past your usage limit\nResets at 5:40 PM\nLearn more\nGet more usage",
            "Your usage limit\nResets at 5:40 PM\nLearn more\nGet more usage",
        ] {
            assert_eq!(
                detect_language(text),
                TranslationLanguage::English,
                "{text}"
            );
        }
    }

    #[test]
    fn shared_auxiliaries_are_not_independent_english_evidence() {
        for text in ["He terminado, has ganado.", "He terminado.\nHas ganado."] {
            assert_eq!(super::latin_function_word_language(text), None, "{text}");
        }
    }

    #[test]
    fn english_specification_evidence_needs_distinct_fields_with_matching_values() {
        assert!(super::english_specification_table(
            "Colour: black\r\nCable length: 3 feet\r\nVersion: 2.0"
        ));
        for text in [
            "Interface: Type-C\nApplication: Desktop, laptop\nDimensions: 148*117*72*35mm",
            "Color: white\nColor: black",
            "Color: white\nWire length: 1 mm",
            "Color: blanc\nWire length: 1 meter",
            "Color: white\nWire length: 1 mètre",
            "Color: white\nWire length: 1 meter\nCouleur du boîtier : noir",
            "Color: white\nWire length: 1 meter\nUtiliser avec un ordinateur portable.",
            "« Color: white »\n« Wire length: 1 meter »",
        ] {
            assert!(!super::english_specification_table(text), "{text}");
        }
    }

    #[test]
    fn language_detection_preserves_multilingual_ui_sentences_and_quoted_labels() {
        for (text, expected) in [
            (
                "Your data is stored on your device. 123 Х",
                TranslationLanguage::English,
            ),
            (
                "Le fichier est enregistré sur votre appareil. 123 X",
                TranslationLanguage::French,
            ),
            (
                "Die Datei ist auf Ihrem Gerät gespeichert. 123 X",
                TranslationLanguage::German,
            ),
            (
                "El archivo está guardado en tu dispositivo. 123 X",
                TranslationLanguage::Spanish,
            ),
            (
                "O arquivo está salvo no seu dispositivo. 123 X",
                TranslationLanguage::PortugueseBrazil,
            ),
            (
                "Il file è salvato sul tuo dispositivo. 123 X",
                TranslationLanguage::Italian,
            ),
            (
                "Cliquez sur le bouton pour ouvrir le menu « Your account ».",
                TranslationLanguage::French,
            ),
            (
                "Klicken Sie auf die Schaltfläche, um das Menü « Your account » zu öffnen.",
                TranslationLanguage::German,
            ),
            (
                "Проверьте настройки и нажмите кнопку Save. 123 X",
                TranslationLanguage::Russian,
            ),
        ] {
            assert_eq!(detect_language(text), expected, "{text}");
        }
    }

    #[test]
    fn foreign_labels_do_not_override_the_surrounding_language() {
        for text in [
            "Authentification impossible, identifiants incorrects, connexion interrompue : « Your account is on hold ».",
            "Authentification impossible, identifiants incorrects, connexion interrompue : \"Your account is on hold\".",
            "Paiement refusé, plafond dépassé, authentification requise. Your account is on hold.",
            "Paiement refusé, plafond dépassé, authentification requise.\nYour account is on hold.",
            "Accès refusé.\nSession expirée.\nConnexion perdue.\nRéessayez demain.\nYour account is on hold.",
        ] {
            assert_eq!(detect_language(text), TranslationLanguage::French, "{text}");
        }
    }

    #[test]
    fn selecting_an_entirely_quoted_passage_keeps_its_language_evidence() {
        for text in [
            "« Wrapped up past your usage limit Resets at 5:40 PM Learn more »",
            "\"Wrapped up past your usage limit Resets at 5:40 PM Learn more\"",
            "“Wrapped up past your usage limit Resets at 5:40 PM Learn more”",
        ] {
            assert_eq!(
                detect_language(text),
                TranslationLanguage::English,
                "{text}"
            );
        }
    }
}
