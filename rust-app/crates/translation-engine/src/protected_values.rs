use std::collections::BTreeMap;

use crate::compact_screen_lexicon::PercentageRole;
use rust_app_core::text_values::{decimal_digit, named_month_number};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ProtectedValue {
    Exact(String),
    Formatted { raw: String, canonical: String },
}

impl ProtectedValue {
    fn raw(&self) -> &str {
        match self {
            Self::Exact(raw) | Self::Formatted { raw, .. } => raw,
        }
    }
}

/// Compares protected values without rewriting either text. Exact spellings are
/// matched first. Formatting equivalence applies to plain numbers, percentages,
/// and two-part ranges and ratios, with their signs and digits intact.
pub fn protected_values_match(source: &str, translated: &str) -> bool {
    let source_values = scan(source);
    let translated_values = scan(translated);
    let source_dates = named_dates(source, &source_values);
    let translated_dates = named_dates(translated, &translated_values);
    if !named_dates_match(&source_dates, &translated_dates) {
        return false;
    }
    let source_roles = roles_by_percentage(source, &source_values);
    let translated_roles = roles_by_percentage(translated, &translated_values);
    if source_roles.iter().any(|(value, roles)| {
        translated_roles
            .get(value)
            .is_some_and(|candidate| !roles.can_match(candidate))
    }) {
        return false;
    }
    let mut expected = sorted_values(source_values);
    let mut actual = sorted_values(translated_values);
    // Consume exact spellings first, including unchanged values next to units
    // whose spacing changed. Sorting puts protected IDs before flexible values.
    expected.retain(|value| {
        if let Some(index) = actual
            .iter()
            .position(|candidate| value.raw() == candidate.raw())
        {
            actual.remove(index);
            false
        } else {
            true
        }
    });
    let canonical_values = |values: Vec<ProtectedValue>| {
        let mut values = values
            .into_iter()
            .map(|value| match value {
                ProtectedValue::Formatted { canonical, .. } => Some(canonical),
                ProtectedValue::Exact(_) => None,
            })
            .collect::<Option<Vec<_>>>()?;
        values.sort();
        Some(values)
    };
    match (canonical_values(expected), canonical_values(actual)) {
        (Some(expected), Some(actual)) => expected == actual,
        _ => false,
    }
}

fn named_dates_match(source: &[(u16, usize, u8)], translated: &[(u16, usize, u8)]) -> bool {
    if source.len() == translated.len() {
        return source == translated;
    }

    let months_by_day = |dates: &[(u16, usize, u8)]| {
        let mut months = BTreeMap::<(u16, u8), Vec<usize>>::new();
        for &(year, month, day) in dates {
            months.entry((year, day)).or_default().push(month);
        }
        months
    };
    let translated = months_by_day(translated);
    months_by_day(source)
        .into_iter()
        .all(|(date, source_months)| {
            let Some(translated_months) = translated.get(&date) else {
                return true;
            };
            // Compare known months for every matching day and year. Dates in an
            // unknown format still fall back to the separate numeric check.
            let (shorter, longer) = if source_months.len() <= translated_months.len() {
                (&source_months, translated_months)
            } else {
                (translated_months, &source_months)
            };
            // The dates are originally sorted by year, month and day, so the
            // months for a given day are sorted and each occurrence is used once.
            let mut remaining = longer.iter();
            shorter
                .iter()
                .all(|month| remaining.any(|candidate| candidate == month))
        })
}

// Compare complete dates as units so a translated month or a day borrowed
// from another quantity cannot evade the separate numeric comparison.
// If either text uses date forms we do not recognize, keep the numeric check.
fn named_dates(text: &str, spans: &[(usize, usize, ProtectedValue)]) -> Vec<(u16, usize, u8)> {
    let mut dates = spans
        .windows(2)
        .filter_map(|pair| {
            let (day_start, day_end, day) = &pair[0];
            let (year_start, year_end, year) = &pair[1];
            let day = canonical_digits(day.raw())?;
            let year = canonical_digits(year.raw())?;
            if !(1..=2).contains(&day.len())
                || year.len() != 4
                || text[*year_end..].starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
            {
                return None;
            }
            let day = day
                .parse::<u8>()
                .ok()
                .filter(|day| (1..=31).contains(day))?;
            let year = year.parse::<u16>().ok()?;
            let month = month_in_date(&text[..*day_start], text.get(*day_end..*year_start)?)?;
            Some((year, month, day))
        })
        .collect::<Vec<_>>();
    dates.sort_unstable();
    dates
}

fn month_in_date(before_day: &str, between_numbers: &str) -> Option<usize> {
    if between_numbers
        .chars()
        .any(|ch| ch.is_whitespace() && !is_numeric_space(ch))
    {
        return None;
    }
    let separator = between_numbers.strip_prefix(',').unwrap_or(between_numbers);
    if !between_numbers.is_empty() && separator.trim_matches(is_numeric_space).is_empty() {
        // Month Day, Year (including a comma with no OCR-detected space).
        let before_month_end = before_day.trim_end_matches(is_numeric_space);
        if before_month_end.len() == before_day.len() {
            return None;
        }
        let month = before_month_end
            .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, '(' | '[' | '"' | '«' | '“'))
            .next()?;
        return named_month_number(month);
    }

    // Day Month Year, Day. Month Year, or Day de Month de Year.
    let between = between_numbers.strip_prefix('.').unwrap_or(between_numbers);
    if !between.starts_with(is_numeric_space) || !between.ends_with(is_numeric_space) {
        return None;
    }
    let mut words = between.split_whitespace();
    match (words.next()?, words.next(), words.next(), words.next()) {
        (month, None, None, None) => named_month_number(month),
        (first, Some(month), Some(last), None)
            if first.eq_ignore_ascii_case("de") && last.eq_ignore_ascii_case("de") =>
        {
            named_month_number(month)
        }
        _ => None,
    }
}

#[derive(Default)]
struct PercentageRoles {
    named: BTreeMap<PercentageRole, usize>,
    unknown: usize,
}

impl PercentageRoles {
    fn can_match(&self, other: &Self) -> bool {
        // Each known label needs its counterpart or one still-unidentified item
        // with the same percentage. The numeric check also verifies multiplicity.
        self.named
            .iter()
            .map(|(role, count)| count.saturating_sub(other.named.get(role).copied().unwrap_or(0)))
            .sum::<usize>()
            <= other.unknown
    }
}

fn roles_by_percentage<'a>(
    text: &str,
    spans: &'a [(usize, usize, ProtectedValue)],
) -> BTreeMap<&'a str, PercentageRoles> {
    let mut result: BTreeMap<&str, PercentageRoles> = BTreeMap::new();
    // A recognized standalone label must belong to one compact list item.
    // The numeric span already includes any decimal comma within the value.
    let separators = [',', ';', '\n', '\r', '|', '•'];
    let before = |start| text[..start].rsplit(separators).next().unwrap_or("");
    let after = |end| text[end..].split(separators).next().unwrap_or("");
    let percentages = spans
        .iter()
        .filter(|(_, _, value)| value.raw().ends_with('%'))
        .collect::<Vec<_>>();
    let mut roles = percentages
        .iter()
        .map(|(start, end, _)| percentage_role(before(*start), after(*end)))
        .collect::<Vec<_>>();

    for (index, pair) in percentages.windows(2).enumerate() {
        let (left_start, left_end, _) = pair[0];
        let (right_start, right_end, _) = pair[1];
        let Some(between) = text.get(*left_end..*right_start) else {
            continue;
        };
        if let Some((left, right)) =
            sentence_percentage_roles(before(*left_start), between, after(*right_end))
        {
            roles[index] = Some(left);
            roles[index + 1] = Some(right);
            continue;
        }
        let Some((offset, word)) = between.unicode_word_indices().find(|(_, word)| {
            ["and", "et", "y"]
                .iter()
                .any(|conjunction| word.eq_ignore_ascii_case(conjunction))
                || matches!(*word, "и" | "И")
        }) else {
            continue;
        };
        let left_tail = between[..offset].trim_end();
        let left_tail = left_tail.strip_suffix(',').unwrap_or(left_tail);
        let right_head = &between[offset + word.len()..];
        // A conjunction can also coordinate two labels sharing one value.
        // Bind it only if each side has its own complete role and percentage.
        if let (Some(left), Some(right)) = (
            percentage_role(before(*left_start), left_tail),
            percentage_role(right_head, after(*right_end)),
        ) {
            roles[index] = Some(left);
            roles[index + 1] = Some(right);
        }
    }
    for ((_, _, value), role) in percentages.into_iter().zip(roles) {
        let key = match value {
            ProtectedValue::Exact(raw) => raw,
            ProtectedValue::Formatted { canonical, .. } => canonical,
        };
        let entry = result.entry(key).or_default();
        if let Some(role) = role {
            *entry.named.entry(role).or_default() += 1;
        } else {
            entry.unknown += 1;
        }
    }
    result
}

fn sentence_percentage_roles(
    before: &str,
    between: &str,
    after: &str,
) -> Option<(PercentageRole, PercentageRole)> {
    fn sentence_dots(text: &str) -> impl DoubleEndedIterator<Item = usize> + '_ {
        text.match_indices('.').filter_map(move |(offset, _)| {
            (!text[..offset].ends_with('.') && text[offset + 1..].starts_with(char::is_whitespace))
                .then_some(offset)
        })
    }
    // A single full stop separates these adjacent percentages only when each
    // side is a complete named item. Decimal points and dots inside URLs do not
    // end an item. Surrounding sentences do not belong to either label.
    let mut dots = sentence_dots(between);
    let dot = dots.next()?;
    if dots.next().is_some() {
        return None;
    }
    let left = sentence_dots(before)
        .next_back()
        .map_or(before, |i| &before[i + 1..]);
    let right = sentence_dots(after).next().map_or(after, |i| &after[..i]);
    Some((
        percentage_role(left, &between[..dot])?,
        percentage_role(&between[dot + 1..], right)?,
    ))
}

fn percentage_role(before: &str, after: &str) -> Option<PercentageRole> {
    let trim_label = |character: char| {
        character.is_whitespace() || matches!(character, ':' | '=' | '.' | '!' | '?')
    };
    let label = match (
        before.trim_matches(trim_label),
        after.trim_matches(trim_label),
    ) {
        ("", label) | (label, "") => label,
        _ => return None,
    };
    crate::compact_screen_lexicon::percentage_role(&label.to_lowercase())
}

fn protected_number(text: &str, start: usize, end: usize) -> ProtectedValue {
    let value = &text[start..end];
    let exact = || ProtectedValue::Exact(value.to_owned());
    let attached_prefix = text[..start].chars().next_back().is_some_and(|character| {
        character.is_alphanumeric()
            || is_numeric_sign(character)
            || matches!(character, '_' | '.' | ',' | ':' | '/')
    });
    let mut suffix = text[end..].chars();
    let attached_suffix = suffix.next().is_some_and(|character| {
        character.is_alphanumeric()
            || is_numeric_sign(character)
            || matches!(character, '_' | ':' | '/')
            || (character == '.' && suffix.next().is_some_and(char::is_alphanumeric))
    });
    let attached_seconds = !value.ends_with('%') && is_complete_seconds_suffix(&text[end..]);
    if attached_prefix || (attached_suffix && !attached_seconds) {
        return exact();
    }
    if let Some(canonical) = canonical_number(value) {
        ProtectedValue::Formatted {
            raw: value.to_owned(),
            canonical,
        }
    } else {
        exact()
    }
}

fn canonical_number(raw: &str) -> Option<String> {
    let (number, percent) = raw.strip_suffix('%').map_or((raw, ""), |base| {
        (base.trim_end_matches(is_numeric_space), "%")
    });
    let (sign, unsigned) = number
        .chars()
        .next()
        .filter(|&character| is_numeric_sign(character))
        .map_or(("", number), |sign| {
            let (prefix, rest) = number.split_at(sign.len_utf8());
            (prefix, rest.trim_start_matches(is_numeric_space))
        });
    if let Some((left, right)) = unsigned.split_once('/') {
        let left = left.trim_matches(is_numeric_space);
        let right = right.trim_matches(is_numeric_space);
        // Ratios retain the two integers in order. A date with three parts or
        // an identifier with a slash keeps the original spelling.
        if !percent.is_empty() {
            return None;
        }
        let left = canonical_digits(left)?;
        let right = canonical_digits(right)?;
        return Some(format!("{sign}{left}/{right}"));
    }
    if let Some((lower, upper)) = unsigned.split_once(is_range_separator) {
        let lower = canonical_decimal(lower.trim_matches(is_numeric_space))?;
        let upper = canonical_decimal(upper.trim_matches(is_numeric_space))?;
        return Some(format!("{sign}{lower}-{upper}{percent}"));
    }
    let number = canonical_decimal(unsigned)?;
    Some(format!("{sign}{number}{percent}"))
}

fn canonical_decimal(number: &str) -> Option<String> {
    if let Some(digits) = canonical_digits(number) {
        return Some(digits);
    }
    let (integer, fraction) = number.split_once(['.', ','])?;
    // Longer fractional groups may be thousands groups. Preserve ambiguous
    // values byte for byte, along with all digits in recognized decimals.
    let integer = canonical_digits(integer)?;
    let fraction = canonical_digits(fraction)?;
    (1..=2)
        .contains(&fraction.len())
        .then(|| format!("{integer}.{fraction}"))
}

fn canonical_digits(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    text.chars().map(decimal_digit).collect()
}

fn is_numeric_space(character: char) -> bool {
    character.is_whitespace()
        && !matches!(
            character,
            '\r' | '\n' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        )
}

fn is_range_separator(character: char) -> bool {
    matches!(character, '-' | '‐' | '‑' | '‒' | '–' | '—')
}

fn next_nonspace(characters: &[(usize, char)], mut index: usize) -> usize {
    while characters
        .get(index)
        .is_some_and(|&(_, character)| is_numeric_space(character))
    {
        index += 1;
    }
    index
}

fn is_numeric_sign(character: char) -> bool {
    matches!(
        character,
        '+' | '-' | '−' | '﹣' | '－' | '﹢' | '＋' | '±' | '∓'
    )
}

fn is_complete_seconds_suffix(suffix: &str) -> bool {
    let Some(remainder) = suffix
        .strip_prefix('s')
        .or_else(|| suffix.strip_prefix('с'))
    else {
        return false;
    };
    // Only the complete seconds abbreviation is a unit. Do not reinterpret
    // serials, identifiers, paths, or other arbitrary alphanumeric suffixes.
    let mut boundary = remainder.chars();
    match boundary.next() {
        None => true,
        Some(character) if character.is_whitespace() => true,
        Some('.') => boundary.next().is_none_or(|character| {
            character.is_whitespace() || matches!(character, ')' | ']' | '}' | '"' | '\'')
        }),
        Some(character) => matches!(character, ',' | ';' | '!' | '?' | ')' | ']' | '}'),
    }
}

pub(crate) fn protected_values(text: &str) -> Vec<ProtectedValue> {
    sorted_values(scan(text))
}

/// Links, paths, code and file names, as they are written in the text.
pub(crate) fn protected_literals(text: &str) -> Vec<&str> {
    rust_app_core::text_values::technical_literal_spans(text)
        .into_iter()
        .map(|(start, end)| &text[start..end])
        .collect()
}

fn sorted_values(spans: Vec<(usize, usize, ProtectedValue)>) -> Vec<ProtectedValue> {
    let mut values = spans
        .into_iter()
        .map(|(_, _, value)| value)
        .collect::<Vec<_>>();
    values.sort();
    values
}

/// Byte ranges a translation must copy unchanged: numbers, dates, times, URLs
/// and `{placeholders}`. Overlapping ranges merge, so a number inside a URL is
/// part of that URL. Trademark signs stay in the text: they need no mask.
pub(crate) fn protected_value_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = scan(text)
        .into_iter()
        .filter(|(start, end, _)| !matches!(&text[*start..*end], "™" | "©" | "®"))
        .map(|(start, end, _)| (start, end))
        .collect::<Vec<_>>();
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start < last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn scan(text: &str) -> Vec<(usize, usize, ProtectedValue)> {
    let mut values = Vec::new();
    let characters = text.char_indices().collect::<Vec<_>>();
    let mut index = 0;
    while index < characters.len() {
        let (byte, character) = characters[index];
        let first_digit = if is_numeric_sign(character) {
            next_nonspace(&characters, index + 1)
        } else {
            index
        };
        let signed_number = is_numeric_sign(character)
            && characters
                .get(first_digit)
                .is_some_and(|&(_, next)| decimal_digit(next).is_some());
        if decimal_digit(character).is_some() || signed_number {
            let (digit_start, digit) = characters[first_digit];
            let mut end = digit_start + digit.len_utf8();
            index = first_digit + 1;
            while index < characters.len() {
                let glue = next_nonspace(&characters, index);
                let Some(&(next_byte, next)) = characters.get(glue) else {
                    break;
                };
                let digits_after_glue = if next == '/' || is_range_separator(next) {
                    next_nonspace(&characters, glue + 1)
                } else {
                    glue + 1
                };
                let numeric_separator = (next == '/'
                    || is_range_separator(next)
                    // Keep Arabic decimal and grouping punctuation inside the
                    // same span. Those spellings are still compared exactly.
                    || (glue == index && matches!(next, '.' | ',' | ':' | '٫' | '٬')))
                    && characters
                        .get(digits_after_glue)
                        .is_some_and(|&(_, following)| decimal_digit(following).is_some())
                    && !(next == ','
                        && rust_app_core::text_values::named_month_date_comma(
                            text, byte, next_byte,
                        ));
                if numeric_separator {
                    let (digit_start, digit) = characters[digits_after_glue];
                    end = digit_start + digit.len_utf8();
                    index = digits_after_glue + 1;
                } else if glue == index && decimal_digit(next).is_some() {
                    end = next_byte + next.len_utf8();
                    index += 1;
                } else if matches!(next, '%' | '٪') {
                    end = next_byte + next.len_utf8();
                    index = glue + 1;
                    break;
                } else {
                    break;
                }
            }
            values.push((byte, end, protected_number(text, byte, end)));
            continue;
        }
        if character == '{'
            && let Some(relative_end) = text[byte..].find('}')
        {
            let end = byte + relative_end + 1;
            values.push((byte, end, ProtectedValue::Exact(text[byte..end].to_owned())));
            while index < characters.len() && characters[index].0 < end {
                index += 1;
            }
            continue;
        }
        if matches!(character, '™' | '©' | '®') {
            values.push((
                byte,
                byte + character.len_utf8(),
                ProtectedValue::Exact(character.to_string()),
            ));
        }
        index += 1;
    }
    values.extend(
        rust_app_core::text_values::technical_literal_spans(text)
            .into_iter()
            .map(|(start, end)| {
                (
                    start,
                    end,
                    ProtectedValue::Exact(text[start..end].to_owned()),
                )
            }),
    );
    values
}

#[cfg(test)]
mod tests {
    use super::{protected_value_spans, protected_values_match};

    #[test]
    fn standalone_numbers_match_across_supported_digit_scripts() {
        for (one_two, one_three) in [("١٢", "١٣"), ("۱۲", "۱۳"), ("१२", "१३")] {
            assert!(protected_values_match(
                &format!("Total: {one_two}"),
                &format!("Всего {one_two}")
            ));
            assert!(protected_values_match(
                &format!("Total: {one_two}"),
                "Всего 12"
            ));
            assert!(!protected_values_match(
                &format!("Total: {one_two}"),
                &format!("Всего {one_three}")
            ));
        }
    }

    #[test]
    fn localized_digits_preserve_multiplicity_and_order_within_values() {
        assert!(protected_values_match(
            "Counts: ١٢ and ३० and ۱۲",
            "Counts: 30 and 12 and 12"
        ));
        assert!(!protected_values_match(
            "Counts: ١٢ and ३० and ۱۲",
            "Counts: 30 and 12 and 30"
        ));
        assert!(protected_values_match("Ratio १२/३०", "Ratio 12 / 30"));
        assert!(!protected_values_match("Ratio १२/३०", "Ratio 30 / 12"));
        assert!(!protected_values_match("Range ١٢–٣٠", "Range 30–12"));
    }

    #[test]
    fn digit_script_normalization_keeps_identifiers_and_ambiguous_values_exact() {
        assert!(!protected_values_match("Version A١٢", "Version A12"));
        assert!(!protected_values_match(
            "Open https://example.net/parts/१२",
            "Open https://example.net/parts/12"
        ));
        assert!(!protected_values_match(
            "Date १२/०३/२०२६",
            "Date 12/03/2026"
        ));
        assert!(protected_values_match("Total ١٢٫٣٤", "Total ١٢٫٣٤"));
        assert!(!protected_values_match("Total ١٢٫٣٤", "Total ٣٤٫١٢"));
        assert!(!protected_values_match("Total ١٢٬٣٤٥", "Total ٣٤٥٬١٢"));
    }

    #[test]
    fn keyboard_note_allows_localized_ranges_without_changing_either_bound() {
        let source = "Allow 1-3 cm (0.4-1.18 inches).";
        for candidate in [
            "Допуск 1–3 см (0,4–1,18 дюйма).",
            "Допуск 1—3 см (0,4‑1,18 дюйма).",
        ] {
            assert!(protected_values_match(source, candidate), "{candidate}");
        }
        for candidate in [
            "Допуск 3–1 см (0,4–1,18 дюйма).",
            "Допуск 1–3 см (0,4–1,19 дюйма).",
            "Допуск 1–3 см (1,18–0,4 дюйма).",
        ] {
            assert!(!protected_values_match(source, candidate), "{candidate}");
        }
    }

    #[test]
    fn spaced_sign_percent_and_ratio_keep_their_meaning() {
        for (source, candidate) in [
            ("+ 15% Debuff Duration", "+15 % к длительности ослаблений"),
            (
                "+ 15% Debuff Duration",
                "+ 15\u{a0}% к длительности ослаблений",
            ),
            ("HP 12 / 30", "Здоровье 12/30"),
        ] {
            assert!(protected_values_match(source, candidate), "{candidate}");
        }
    }

    #[test]
    fn spaced_sign_and_ratio_cannot_change_or_disappear() {
        for (source, candidate) in [
            ("+ 15% Debuff Duration", "− 15% к длительности ослаблений"),
            ("+ 15% Debuff Duration", "15% к длительности ослаблений"),
            ("HP 12 / 30", "Здоровье 30 / 12"),
            ("HP 12 / 30", "Здоровье 12 и 30"),
        ] {
            assert!(!protected_values_match(source, candidate), "{candidate}");
        }
    }

    #[test]
    fn percentages_stay_with_damage_and_speed_even_when_translated_clauses_move() {
        let source = "15% Damage, 10% Speed";
        assert!(!protected_values_match(source, "10% урона, 15% скорости"));
        assert!(protected_values_match(source, "10% скорости, урон 15%"));
        assert!(protected_values_match(source, "Урон 15%, скорость 10%"));
    }

    #[test]
    fn sentence_separated_percentage_labels_keep_their_own_values() {
        for (source, swapped, reordered) in [
            (
                "Damage: 15%. Speed: 10%.",
                "Урон: 10%. Скорость: 15%.",
                "Скорость: 10%. Урон: 15%.",
            ),
            (
                "15.5% Damage. 10.25% Speed.",
                "10,25% урона. 15,5% скорости.",
                "10,25% скорости. 15,5% урона.",
            ),
            (
                "Damage: 15%. Speed: 10%. Armor: 5%.",
                "Урон: 15%. Скорость: 5%. Броня: 10%.",
                "Броня: 5%. Скорость: 10%. Урон: 15%.",
            ),
        ] {
            assert!(
                !protected_values_match(source, swapped),
                "{source} -> {swapped}"
            );
            assert!(
                protected_values_match(source, reordered),
                "{source} -> {reordered}"
            );
        }

        for ambiguous in [
            "Damage and speed: 15%. Bonus: 10%.",
            "Damage: 15%... Speed: 10%.",
        ] {
            assert!(
                super::roles_by_percentage(ambiguous, &super::scan(ambiguous))
                    .values()
                    .all(|roles| roles.named.is_empty()),
                "{ambiguous}"
            );
        }
        let link = "GET https://example.test/v1.2/Speed?rate=15%";
        assert!(protected_values_match(link, link));
        assert!(!protected_values_match(
            link,
            "GET https://example.test/v1.2/Damage?rate=15%"
        ));
    }

    #[test]
    fn armor_percentages_stay_with_armor_when_items_move() {
        for (source, reordered, swapped) in [
            (
                "15% Armor, 10% Speed",
                "10% скорости, 15% брони",
                "10% брони, 15% скорости",
            ),
            (
                "Armour: +15% AND Damage: +10%",
                "Урон: +10% и броня: +15%",
                "+10% к броне и +15% к урону",
            ),
        ] {
            assert!(!protected_values_match(source, swapped), "{swapped}");
            assert!(protected_values_match(source, reordered), "{reordered}");
            assert!(protected_values_match(reordered, source), "{reordered}");
        }

        // Preserve numeric checks when a valid contextual label is outside the dictionary.
        assert!(protected_values_match(
            "15% Armor, 10% Speed",
            "10% скорости, 15% защиты"
        ));
    }

    #[test]
    fn roles_preserve_decimal_percentages_and_repeated_values() {
        let source = "Damage: 2.5%; Speed: 4.5%; Damage: 4.5%";
        assert!(protected_values_match(
            source,
            "4,5 % скорости\n4,5 % к урону\nУрон: 2,5 %"
        ));
        assert!(!protected_values_match(
            source,
            "2,5 % скорости\n4,5 % к урону\nУрон: 4,5 %"
        ));
    }

    #[test]
    fn a_conjunction_preserves_independently_labelled_percentages() {
        for source in ["15% Damage, 10% Speed", "Damage 15% AND Speed 10%"] {
            assert!(!protected_values_match(source, "10% урона и 15% скорости"));
            assert!(protected_values_match(source, "10% скорости и урон 15%"));
        }
        let oxford = "Damage: +2.5%, Speed: −4%, and Damage: +1%";
        assert!(protected_values_match(
            oxford,
            "+1% урона, +2,5% урона и −4% скорости"
        ));
        assert!(!protected_values_match(
            oxford,
            "+1% урона, −4% урона и +2,5% скорости"
        ));
        assert!(!protected_values_match(
            oxford,
            "+1% урона, +2,5% урона и +4% скорости"
        ));
        for ambiguous in [
            "Damage and speed: 15%",
            "Damage and speed: 15% and damage: 10%",
            "15% damage and attack speed 10%",
        ] {
            assert!(
                super::roles_by_percentage(ambiguous, &super::scan(ambiguous))
                    .values()
                    .all(|roles| roles.named.is_empty()),
                "{ambiguous}"
            );
        }
        let link = "GET https://example.test/15%, 10% speed";
        assert!(protected_values_match(link, link));
    }

    #[test]
    fn compound_percentage_roles_preserve_each_named_modifier_when_items_move() {
        let source = "+ 15% Debuff Duration\n+ 10% Spell Amplification";
        let reordered = "+10 % к усилению заклинаний, +15 % к длительности ослаблений";
        assert!(protected_values_match(source, reordered));
        assert!(protected_values_match(reordered, source));
        assert!(!protected_values_match(
            source,
            "+15 % к усилению заклинаний, +10 % к длительности ослаблений"
        ));
        // The neighboring title obscures the last source label. The two explicit
        // labels attached to +15% still disagree across source and translation.
        assert!(!protected_values_match(
            "+ 15% Debuff Duration\n+ 10% Spell Amplification Timeless",
            "+10 % к длительности ослаблений\n+15 % к усилению заклинаний"
        ));
        assert!(!protected_values_match(
            "Spell Amplification 3%, Damage 8%",
            "Другое: 3%, усиление заклинаний: 8%"
        ));
    }

    #[test]
    fn ordinary_percentage_roles_bind_french_and_spanish_labels_across_languages() {
        let english = "15% Damage, 10% Speed";
        for (reordered, swapped) in [
            (
                "10 % de vitesse, 15 % de dégâts",
                "10 % de dégâts, 15 % de vitesse",
            ),
            (
                "Vitesse : 10 % et dégâts : 15 %",
                "Vitesse : 15 % et dégâts : 10 %",
            ),
            (
                "10 % de velocidad y 15 % de daño",
                "10 % de daño y 15 % de velocidad",
            ),
        ] {
            assert!(protected_values_match(english, reordered), "{reordered}");
            assert!(protected_values_match(reordered, english), "{reordered}");
            assert!(!protected_values_match(english, swapped), "{swapped}");
        }
        assert!(!protected_values_match(
            "10 % de vitesse, 15 % de dégâts",
            "15 % de velocidad y 10 % de daño"
        ));
    }

    #[test]
    fn damage_taken_percentages_stay_with_their_own_modifier() {
        for (source, reordered, swapped) in [
            (
                "Damage taken: 15%, Speed: 10%",
                "10% скорости, 15% получаемого урона",
                "15% скорости, 10% получаемого урона",
            ),
            (
                "+15% Incoming damage and +10% Damage",
                "+10% к урону и +15% к получаемому урону",
                "+15% к урону и +10% к получаемому урону",
            ),
        ] {
            assert!(protected_values_match(source, reordered), "{reordered}");
            assert!(protected_values_match(reordered, source), "{reordered}");
            assert!(!protected_values_match(source, swapped), "{swapped}");
            assert!(!protected_values_match(swapped, source), "{swapped}");
        }
        assert!(protected_values_match(
            "Damage taken: 15%",
            "Получаемый урон: 15%"
        ));
    }

    #[test]
    fn unknown_percentage_labels_and_shared_values_do_not_imply_a_role() {
        for ambiguous in [
            "Debuff Duration Resistance: 15%, Spell Amplification Cap: 10%",
            "Усиление заклинаний противника: 10%, длительность: 15%",
            "Dégâts et vitesse : 15 %",
            "Daño y velocidad: 15 %",
            "15 % de dégâts reçus, 10 % de vitesse de lecture",
            "15 % de daño recibido, 10 % de velocidad de ataque",
            "Schadensdauer: 15%, Zauberstärke: 10%",
        ] {
            assert!(
                super::roles_by_percentage(ambiguous, &super::scan(ambiguous))
                    .values()
                    .all(|roles| roles.named.is_empty()),
                "{ambiguous}"
            );
        }
    }

    #[test]
    fn percentage_role_evidence_accounts_for_unrecognized_synonyms_and_repeated_values() {
        for (source, translated) in [
            ("Damage: 15%, Damage: 10%", "15% de dégâts, 10% de dommages"),
            ("Damage 15%, Dmg 10%", "15% de dommages, 10% de dégâts"),
            ("Damage 15%, Speed 15%", "15% de vitesse, 15% de dégâts"),
        ] {
            assert!(protected_values_match(source, translated));
            assert!(protected_values_match(translated, source));
        }
        assert!(!protected_values_match(
            "Damage 15%, Speed 15%",
            "15% de dégâts, 15% de dégâts"
        ));
        assert!(!protected_values_match(
            "Dégâts : 15 %",
            "15 % de velocidad"
        ));
    }

    #[test]
    fn translation_preserves_file_names_and_path_case_from_the_ocr_input() {
        let source = r#"Ejecute "MINI KeyBoard.exe" en \Release"#;
        for candidate in [
            r#"Run “MiNl KeyBoard.exe” in \Release"#,
            r#"Run “MINI KeyBoard.exe” in Release mode"#,
            r#"Run “MINI KeyBoard.EXE” in \Release"#,
        ] {
            assert!(!protected_values_match(source, candidate), "{candidate}");
        }
        assert!(protected_values_match(
            source,
            r#"Run “MINI KeyBoard.exe” in \Release."#
        ));
        assert!(protected_values_match(
            source,
            r#"Запустите «MINI KeyBoard.exe» в \Release."#
        ));
        assert!(!protected_values_match(
            "GET /v1/openFile",
            "GET /V1/OPENFILE"
        ));
        assert!(!protected_values_match(
            r#"Open "C:\Program Files\App\Report.txt""#,
            r#"Откройте "C:\Program Files\App\report.txt""#
        ));
    }

    #[test]
    fn balanced_url_delimiters_are_required_in_translations_and_request_targets() {
        assert!(protected_values_match(
            "Read (https://example.test/wiki/Thing_(game)).",
            "См. (https://example.test/wiki/Thing_(game))!"
        ));
        for (source, translated, damaged) in [
            (
                "Open https://example.test/wiki/Thing_(game)",
                "Откройте (https://example.test/wiki/Thing_(game))",
                "Откройте https://example.test/wiki/Thing_(game",
            ),
            (
                "GET https://example.test/wiki/Thing_(game)",
                "Запрос: GET https://example.test/wiki/Thing_(game)",
                "Запрос: GET https://example.test/wiki/Thing_(game",
            ),
            (
                "Open http://[2001:db8::1]",
                "Откройте http://[2001:db8::1]",
                "Откройте http://[2001:db8::1",
            ),
        ] {
            assert!(
                !protected_values_match(source, damaged),
                "accepted damaged URL: {damaged}"
            );
            assert!(protected_values_match(source, translated), "{translated}");
        }
    }

    #[test]
    fn http_methods_are_exact_and_remain_bound_to_their_own_targets() {
        let source = "GET /v1/openFile";
        assert_eq!(protected_value_spans(source), [(0, source.len())]);
        for changed in [
            "ПЕРЕВЕСТИ /v1/openFile",
            "POST /v1/openFile",
            "get /v1/openFile",
        ] {
            assert!(!protected_values_match(source, changed), "{changed}");
        }
        let two = "Use GET /v1/openFile and DELETE /v2/record.";
        assert!(protected_values_match(
            two,
            "Сначала DELETE /v2/record, затем GET /v1/openFile."
        ));
        assert!(!protected_values_match(
            two,
            "Используйте DELETE /v1/openFile и GET /v2/record."
        ));
        assert!(protected_values_match(
            "GET ready and HEAD home",
            "Приготовьтесь и идите домой"
        ));
    }

    #[test]
    fn unquoted_drive_path_directory_words_are_exact_values() {
        let source = r"Read C:\manuals\macro custom keyboard\keys.json.";
        assert_eq!(protected_value_spans(source), [(5, 47)]);
        assert!(protected_values_match(
            source,
            r"Прочтите C:\manuals\macro custom keyboard\keys.json, затем продолжайте."
        ));
        for changed in [
            r"Прочтите C:\manuals\macro обычай keyboard\keys.json.",
            r"Прочтите C:\manuals\macro Custom keyboard\keys.json.",
            r"Прочтите C:\manuals\macro custom new keyboard\keys.json.",
        ] {
            assert!(!protected_values_match(source, changed), "{changed}");
        }
    }

    #[test]
    fn spans_cover_times_dates_urls_and_placeholders_once() {
        let text = "At 18:30 on 21.09.2026 open https://example.test/a?id=42 {name} ©";
        let spans = protected_value_spans(text)
            .into_iter()
            .map(|(start, end)| &text[start..end])
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            [
                "18:30",
                "21.09.2026",
                "https://example.test/a?id=42",
                "{name}"
            ]
        );
    }

    #[test]
    fn named_month_date_keeps_day_and_year_when_ocr_omits_comma_space() {
        assert!(protected_values_match(
            "February 10,2026. Collect within 30 days.",
            "10 февраля 2026. Заберите в течение 30 дней."
        ));
        for month in [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ] {
            let compact = format!("Date: {month} 10,2026");
            let spaced = format!("Date: {month} 10, 2026");
            assert!(protected_values_match(&compact, &spaced), "{month}");
            assert!(protected_values_match(&spaced, &compact), "{month}");
        }
    }

    #[test]
    fn named_dates_keep_the_month_and_bind_the_day_to_its_year() {
        let source = "February 10,2026. Collect within 30 days.";
        assert!(protected_values_match(
            source,
            "10 февраля 2026. Заберите в течение 30 дней."
        ));
        assert!(!protected_values_match(
            source,
            "10 марта 2026. Заберите в течение 30 дней."
        ));
        assert!(!protected_values_match(
            source,
            "30 января 2026. Заберите в течение 10 дней."
        ));
        assert!(!protected_values_match(
            "January 10, 2026. Collect within 30 days.",
            "30 января 2026. Заберите в течение 10 дней."
        ));

        let two_dates = "May 10, 2025. June 20, 2026.";
        assert!(protected_values_match(
            two_dates,
            "20 de junio de 2026. 10 de mayo de 2025."
        ));
        assert!(!protected_values_match(
            two_dates,
            "20 de junio de 2025. 10 de mayo de 2026."
        ));
        assert!(!protected_values_match("10. März 2025", "10 квітня 2025"));
        assert!(protected_values_match("10. März 2025", "10 березня 2025"));
    }

    #[test]
    fn incomplete_dates_leave_existing_numeric_checks_in_charge() {
        assert!(protected_values_match(
            "On May 10. ID 2026.",
            "10 июня. Идентификатор 2026."
        ));
        assert!(protected_values_match("May 10, 2026.", "१० मई २०२६।"));
        assert!(!protected_values_match("May 10, 2026.", "११ मई २०२६।"));
    }

    #[test]
    fn an_unrecognized_date_does_not_hide_a_changed_month_in_another_date() {
        let source = "Dispatch April 8, 2031. Review June 17, 2031.";
        let correct = "Отправка 8 апреля 2031. Проверка 17 जून 2031.";
        let changed = "Отправка 8 мая 2031. Проверка 17 जून 2031.";
        assert!(protected_values_match(source, correct));
        assert!(!protected_values_match(source, changed));
        assert!(!protected_values_match(changed, source));
        assert!(!protected_values_match(
            "April 8, 2031. May 8, 2031. June 17, 2031.",
            "8 апреля 2031. 8 апреля 2031. 17 जून 2031."
        ));
    }

    #[test]
    fn named_month_date_does_not_relax_numbers_identifiers_or_token_counts() {
        for translated in [
            "11 февраля 2026, срок 30 дней",
            "10 февраля 2027, срок 30 дней",
            "10 февраля 2026, срок 31 день",
            "10 февраля 2026, срок дней",
            "10 февраля 2026, срок 30 и 30 дней",
        ] {
            assert!(!protected_values_match(
                "February 10,2026, within 30 days",
                translated
            ));
        }
        for exact in [
            "10,2026",
            "Cost 10,2026",
            "February 1,234",
            "February 10,2026%",
            "February 10,2026s",
            "February 10,2026.1",
            "February 10,2026/1",
            "February 10,2026,1",
            "February -10,2026",
            "February 0,2026",
            "February 32,2026",
            "February10,2026",
            "id-February 10,2026",
            "https://example.test/10,2026",
            "{February 10,2026}",
        ] {
            assert!(
                !protected_values_match(exact, &exact.replace(',', ", ")),
                "{exact}"
            );
        }
        assert!(!protected_values_match(
            "February 10,2026 https://example.test/a {count} 30",
            "10 февраля 2026 https://example.test/b {count} 30"
        ));
    }

    #[test]
    fn unicode_numeric_signs_cannot_be_lost_or_replaced() {
        for sign in ['−', '﹣', '－', '﹢', '＋', '±', '∓'] {
            for number in ["25", "0.2s", "6.5%"] {
                let source = format!("Change {sign}{number}");
                assert!(protected_values_match(&source, &source));
                assert!(
                    !protected_values_match(&source, &format!("Изменение {number}")),
                    "{source}"
                );
                assert!(
                    !protected_values_match(&source, &format!("Изменение +{number}")),
                    "{source}"
                );
            }
        }
    }

    #[test]
    fn numeric_signs_are_protected_when_attached_to_labels_or_adjacent_values() {
        for (source, changed) in [
            ("Damage:−25", "Урон:25"),
            ("id−25", "id25"),
            ("10−25", "10 25"),
            ("10＋25", "10 25"),
        ] {
            assert!(!protected_values_match(source, changed), "{source}");
        }
    }

    #[test]
    fn unicode_signs_preserve_decimal_locale_rules_without_relaxing_ids() {
        assert!(protected_values_match("Change −0.2s", "Изменение −0,2 с"));
        for source in [
            "id−0.2s",
            "id＋0.2s",
            "https://example.test/−0.2s",
            "{delay_−0.2s}",
        ] {
            assert!(
                !protected_values_match(source, &source.replace('.', ",")),
                "{source}"
            );
        }
    }

    #[test]
    fn attached_seconds_accept_equivalent_decimal_punctuation_at_complete_unit_boundaries() {
        for (source, translated) in [
            (
                "lasts 4.6 seconds. 0.2s after",
                "длится 4,6 секунды. Через 0,2 с",
            ),
            ("Delay 0.2s", "Задержка 0,2с"),
            ("Delay 0.2с", "Задержка 0,2s"),
            ("Delay (0.2s).", "Задержка (0,2с)."),
            ("Delay 0.2s, then", "Задержка 0,2 с, затем"),
            ("Delay 0.2s. Then", "Задержка 0,2с. Затем"),
            (
                "Delta -0.2s and +1.25s, chance 6.5%",
                "Изменение -0,2 с и +1,25с, шанс 6,5%",
            ),
            ("Twice 0.2s and 0.2s", "Дважды 0,2с и 0,2 с"),
        ] {
            assert!(
                protected_values_match(source, translated),
                "{source:?} -> {translated:?}"
            );
        }
    }

    #[test]
    fn attached_seconds_keep_numeric_digits_signs_counts_and_percent_exact() {
        for translated in [
            "0,3 с",
            "0,20 с",
            "-0,2 с",
            "+0,2 с",
            "0,2%",
            "0,2 с 0,2 с",
            "ноль секунд",
        ] {
            assert!(
                !protected_values_match("0.2s", translated),
                "{translated:?}"
            );
        }
        assert!(!protected_values_match("-0.2s", "0,2 с"));
        assert!(!protected_values_match("0.2s 0.2s", "0,2 с"));
        assert!(!protected_values_match("0.2%", "0,2 с"));
    }

    #[test]
    fn locale_normalization_never_reclassifies_identifiers_or_ambiguous_numbers_as_seconds() {
        for source in [
            "v0.2s",
            "id_0.2s",
            "id:0.2s",
            "id/0.2s",
            "id-0.2s",
            "id+0.2s",
            "0.2serial",
            "0.2s_id",
            "0.2s1",
            "0.2s-id",
            "0.2s/id",
            "0.2s:id",
            "0.2s+id",
            "0.2s.id",
            "0.2ms",
            "0.2S",
            "0.2С",
            "0.2%s",
            "0.2x",
            "0.2сек",
            "0.2seconds",
            "1.234s",
            "1.234.56s",
            "1,234.56s",
            "2026.10.04s",
            "https://example.test/0.2s",
            "{delay_0.2s}",
        ] {
            let changed = source.replace('.', ",");
            assert!(!protected_values_match(source, &changed), "{source:?}");
        }
    }

    #[test]
    fn exact_numeric_spellings_remain_valid_when_unit_spacing_changes() {
        for (source, translated) in [
            ("0.2s", "0.2 секунды"),
            ("0.2ms", "0.2 мс"),
            ("6.5s 6.5", "6.5 секунды 6.5с"),
            ("-0.2s and 35%", "-0.2 с и 35%"),
        ] {
            assert!(protected_values_match(source, translated));
        }
    }

    #[test]
    fn unchanged_exact_values_do_not_hide_a_changed_url_placeholder_or_repeated_number() {
        for (source, translated) in [
            (
                "0.2s https://example.test/a {delay}",
                "0,2 с https://example.test/b {delay}",
            ),
            (
                "0.2s https://example.test/a {delay}",
                "0,2 с https://example.test/a {other}",
            ),
            ("0.2s 25 25", "0,2 с 25"),
            ("0.2s ™ © ®", "0,2 с ™ ©"),
        ] {
            assert!(!protected_values_match(source, translated));
        }
    }
}
