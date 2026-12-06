//! Shared rules for recognizing protected text values.

/// Map a decimal digit from a supported writing system to its ASCII value.
#[must_use]
pub fn decimal_digit(character: char) -> Option<char> {
    let zero = match character {
        '0'..='9' => return Some(character),
        '٠'..='٩' => '٠',
        '۰'..='۹' => '۰',
        '०'..='९' => '०',
        _ => return None,
    };
    char::from_u32(u32::from('0') + u32::from(character) - u32::from(zero))
}

/// A bounded screen block containing a number but no word needs no language
/// translation. Keep the original bytes, including signs, spacing and IDs.
#[must_use]
pub fn is_numeric_only_text(text: &str) -> bool {
    if text.len() > rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES {
        return false;
    }
    let mut has_digit = false;
    for character in text.chars() {
        if character.is_alphabetic() {
            return false;
        }
        has_digit |= decimal_digit(character).is_some();
    }
    has_digit
}

// English comes first in each row for OCR dates with a comma after the day.
const MONTH_NAMES: [&str; 12] = [
    "january января январь січня enero janeiro janvier januar gennaio stycznia ledna ocak",
    "february февраля февраль лютого febrero fevereiro février februar febbraio lutego února şubat",
    "march марта март березня marzo março mars märz marca března mart",
    "april апреля апрель квітня abril avril aprile kwietnia dubna nisan",
    "may мая май травня mayo maio mai maggio maja května mayıs",
    "june июня июнь червня junio junho juin juni giugno czerwca června haziran",
    "july июля июль липня julio julho juillet juli luglio lipca července temmuz",
    "august августа август серпня agosto août sierpnia srpna ağustos",
    "september сентября сентябрь вересня septiembre setembro septembre settembre września září eylül",
    "october октября октябрь жовтня octubre outubro octobre oktober ottobre października října ekim",
    "november ноября ноябрь листопада noviembre novembro novembre listopada listopadu kasım",
    "december декабря декабрь грудня diciembre dezembro décembre dezember dicembre grudnia prosince aralık",
];

/// Calendar month for complete names used in supported textual dates.
#[must_use]
pub fn named_month_number(word: &str) -> Option<usize> {
    let word = word.to_lowercase();
    MONTH_NAMES
        .iter()
        .position(|names| names.split_whitespace().any(|name| name == word))
        .map(|index| index + 1)
}

/// Whether an OCR comma separates a named-month date's day and year, as in
/// `February 10,2026`, rather than joining one numeric value. Only complete
/// English month names, days 1–31, and four-digit years with a safe boundary
/// match. The caller must still compare the day/year as counted exact tokens.
/// Indices are UTF-8 byte offsets; invalid offsets or a non-comma return false.
#[must_use]
pub fn named_month_date_comma(text: &str, number_start: usize, comma: usize) -> bool {
    let (Some(day), Some(prefix)) = (text.get(number_start..comma), text.get(..number_start))
    else {
        return false;
    };
    if text.as_bytes().get(comma) != Some(&b',')
        || !(1..=2).contains(&day.len())
        || !day.bytes().all(|byte| byte.is_ascii_digit())
        || !day.parse::<u8>().is_ok_and(|day| (1..=31).contains(&day))
        || !prefix.chars().next_back().is_some_and(char::is_whitespace)
    {
        return false;
    }
    let Some(month) = prefix.split_whitespace().next_back() else {
        return false;
    };
    if !MONTH_NAMES
        .iter()
        .filter_map(|names| names.split_whitespace().next())
        .any(|candidate| month.eq_ignore_ascii_case(candidate))
    {
        return false;
    }
    let Some(year_and_tail) = comma.checked_add(1).and_then(|start| text.get(start..)) else {
        return false;
    };
    let Some(year) = year_and_tail.get(..4) else {
        return false;
    };
    if !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let mut tail = year_and_tail[4..].chars();
    match tail.next() {
        None => true,
        Some(character) if character.is_whitespace() => true,
        Some('.' | ',') => tail.next().is_none_or(|next| !next.is_alphanumeric()),
        Some(character) => {
            !character.is_alphanumeric()
                && !matches!(
                    character,
                    '+' | '-' | '−' | '﹣' | '－' | '﹢' | '＋' | '±' | '∓'
                )
                && !matches!(character, '_' | ':' | '/' | '%')
        }
    }
}

/// Byte ranges of URLs and likely file names and paths. Quoted names and
/// drive-rooted paths with visibly delimited directory components can contain spaces.
pub fn technical_literal_spans(text: &str) -> Vec<(usize, usize)> {
    let is_boundary = |character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '"' | '\''
                    | '`'
                    | '“'
                    | '”'
                    | '„'
                    | '‘'
                    | '’'
                    | '«'
                    | '»'
                    | '「'
                    | '」'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | ';'
                    | ','
            )
    };
    let mut protected = quoted_file_spans(text);
    protected.extend(text.split_whitespace().filter_map(|token| {
        let url = url_in_prose(token)?;
        let start = url.as_ptr() as usize - text.as_ptr() as usize;
        Some((start, start + url.len()))
    }));
    // An HTTP method and its immediate request target are one exact unit.
    // Keeping them together also detects methods swapped between endpoints.
    let requests: Vec<_> = text
        .split(is_boundary)
        .filter(|word| {
            matches!(
                *word,
                "GET"
                    | "HEAD"
                    | "POST"
                    | "PUT"
                    | "DELETE"
                    | "PATCH"
                    | "OPTIONS"
                    | "TRACE"
                    | "CONNECT"
            )
        })
        .filter_map(|method| {
            let start = method.as_ptr() as usize - text.as_ptr() as usize;
            let after = &text[start + method.len()..];
            let target = after.trim_start_matches([' ', '\t']);
            if target.len() == after.len()
                || protected.iter().any(|&(a, b)| a <= start && start < b)
            {
                return None;
            }
            let target_start = text.len() - target.len();
            if is_url(target) {
                // Keep the existing URL scanner's extent, including query strings.
                let &(_, end) = protected.iter().find(|&&(a, _)| a == target_start)?;
                let (_, address) = text[target_start..end].split_once("://")?;
                return address
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphanumeric() || ch == '[')
                    .then_some((start, end));
            }
            let end = http_route_len(target)?;
            Some((start, target_start + end))
        })
        .collect();
    let drive_files: Vec<_> = text
        .match_indices(':')
        .filter_map(|(colon, _)| {
            let start = colon.checked_sub(1)?;
            let bytes = text.as_bytes();
            if !bytes[start].is_ascii_alphabetic()
                || !matches!(bytes.get(colon + 1), Some(b'\\' | b'/'))
                || !text[..start].chars().next_back().is_none_or(is_boundary)
                || protected.iter().any(|&(a, b)| a <= start && start < b)
            {
                return None;
            }
            let end = colon + 2;
            Some((start, end + spaced_drive_tail(&text[end..])?))
        })
        .collect();
    protected.extend(drive_files);
    let mut spans = text
        .split(is_boundary)
        .filter_map(|token| {
            let token = token.trim_end_matches(['.', '!', '?', ':']);
            let start = token.as_ptr() as usize - text.as_ptr() as usize;
            let end = start + token.len();
            (is_technical_literal(token)
                && !protected
                    .iter()
                    .any(|&(left, right)| start < right && end > left))
            .then_some((start, end))
        })
        .collect::<Vec<_>>();
    spans.extend(protected);
    spans.extend(requests);
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start < last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

/// A block with a protected technical literal and no prose needs no translation.
#[must_use]
pub fn is_technical_only_text(text: &str) -> bool {
    if text.len() > rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES {
        return false;
    }
    let spans = technical_literal_spans(text);
    if spans.is_empty() {
        return false;
    }
    let mut cursor = 0;
    for (start, end) in spans {
        if text[cursor..start].chars().any(char::is_alphabetic) {
            return false;
        }
        cursor = end;
    }
    !text[cursor..].chars().any(char::is_alphabetic)
}

fn is_url(text: &str) -> bool {
    text.starts_with("https://") || text.starts_with("http://")
}

fn url_in_prose(token: &str) -> Option<&str> {
    const EDGE: &[char] = &[
        '(', ')', '[', ']', '<', '>', '"', '“', '”', '«', '»', ',', ';', '!', '?',
    ];
    let url = token.trim_start_matches(EDGE);
    if !is_url(url) {
        return None;
    }
    // An explicit prose wrapper can put a sentence period after the last closer.
    let leading = &token[..token.len() - url.len()];
    let address = if leading.ends_with('(') && url.ends_with(").") {
        &url[..url.len() - 1]
    } else {
        url
    };
    let ordinary = address.trim_end_matches(EDGE);
    if !address[ordinary.len()..].contains([')', ']']) {
        return Some(ordinary);
    }
    // Only an opening delimiter inside the address can own a trailing closer.
    // Track both kinds so an outer citation wrapper remains outside the URL.
    let (mut round, mut square) = (0_usize, 0_usize);
    let mut end = ordinary.len();
    for (offset, byte) in address.bytes().enumerate() {
        match byte {
            b'(' => round += 1,
            b'[' => square += 1,
            b')' if round > 0 => {
                round -= 1;
                end = end.max(offset + 1);
            }
            b']' if square > 0 => {
                square -= 1;
                end = end.max(offset + 1);
            }
            _ => {}
        }
    }
    // If the URL owns the last closer, keep its terminal period as well.
    Some(if end == address.len() {
        url
    } else {
        &address[..end]
    })
}

/// A single leading slash followed by a path component. Keep URL-template
/// parameters with their route, and leave punctuation surrounding the request
/// or a bare slash between alternatives in normal text.
fn http_route_len(text: &str) -> Option<usize> {
    let tail = text.strip_prefix('/')?;
    if !tail
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '~' | '{'))
    {
        return None;
    }
    let mut parameter = false;
    let mut end = 1;
    for (i, ch) in tail.char_indices() {
        match ch {
            '{' if !parameter => parameter = true,
            '}' if parameter => parameter = false,
            c if c.is_alphanumeric()
                || matches!(
                    c,
                    '/' | '-'
                        | '_'
                        | '.'
                        | '~'
                        | '%'
                        | '?'
                        | '#'
                        | '='
                        | '&'
                        | '+'
                        | ':'
                        | '@'
                        | '$'
                        | '*'
                        | '!'
                ) => {}
            _ => break,
        }
        end = 1 + i + ch.len_utf8();
    }
    (!parameter).then(|| text[..end].trim_end_matches(['.', '?', '!', ':']).len())
}

/// A space can belong to an unquoted directory when a subsequent separator
/// leads to a file. A bare filename in later prose is not a terminator.
fn spaced_drive_tail(tail: &str) -> Option<usize> {
    let separator = ['\\', '/'];
    let mut start = 0;
    let mut crossed_space = false;
    let mut previous_directory = false;
    for (end, ch) in tail
        .char_indices()
        .chain(std::iter::once((tail.len(), '\0')))
    {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '+' | '~' | '.' | '/' | '\\') {
            continue;
        }
        if !ch.is_whitespace()
            && !matches!(
                ch,
                '\0' | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | ')'
                    | ']'
                    | '}'
                    | '>'
                    | '"'
                    | '\''
                    | '”'
                    | '’'
                    | '»'
                    | '」'
                    | '。'
                    | '，'
                    | '；'
            )
        {
            return None;
        }
        if start < end {
            let word = &tail[start..end];
            let clean = word.trim_end_matches('.');
            if clean
                .split(separator)
                .any(|part| matches!(part, "" | "." | ".."))
            {
                return None;
            }
            let leaf = clean.rsplit(separator).next()?;
            if has_file_extension(leaf) {
                return (crossed_space && clean.contains(separator)).then_some(start + clean.len());
            }
            // A completed file or punctuation ends this candidate. Near the
            // root, "C:\tmp then read logs\file.json" is ambiguous; require the
            // first word after that space to continue an actual directory.
            if clean.len() != word.len()
                || leaf.contains('.')
                || (crossed_space && !previous_directory && !word.contains(separator))
            {
                return None;
            }
            previous_directory |= word.contains(separator);
        }
        if ch != ' ' || end == 0 {
            return None;
        }
        crossed_space = true;
        start = end + 1;
    }
    None
}

fn quoted_file_spans(text: &str) -> Vec<(usize, usize)> {
    let mut quoted = Vec::new();
    let mut opening = None;
    for (index, character) in text.char_indices() {
        if let Some((start, closing)) = opening {
            if character == closing {
                opening = None;
                let contents = &text[start..index];
                if !contents.contains(['\n', '\r']) && is_technical_literal(contents) {
                    quoted.push((start, index));
                }
            }
            continue;
        }
        let closing = match character {
            '"' | '`' => character,
            '“' => '”',
            '„' => '“',
            '‘' => '’',
            '«' => '»',
            '「' => '」',
            '\'' if text[..index]
                .chars()
                .next_back()
                .is_none_or(|previous| !previous.is_alphanumeric()) =>
            {
                '\''
            }
            _ => continue,
        };
        opening = Some((index + character.len_utf8(), closing));
    }
    quoted
}

fn has_file_extension(text: &str) -> bool {
    const FILE_EXTENSIONS: &[&str] = &[
        "bat", "bin", "cfg", "cmd", "conf", "csv", "dll", "doc", "docx", "exe", "gif", "html",
        "ini", "jpg", "json", "log", "md", "msi", "pdf", "png", "ps1", "py", "rs", "sh", "svg",
        "toml", "txt", "xml", "yaml", "yml", "zip",
    ];
    text.rsplit_once('.').is_some_and(|(name, extension)| {
        !name.is_empty()
            && FILE_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

fn is_technical_literal(text: &str) -> bool {
    let has_path_head = |tail: &str| {
        tail.chars()
            .find(|character| *character != '/' && *character != '\\')
            .is_some_and(|character| character.is_alphabetic() || matches!(character, '_' | '.'))
    };
    if is_url(text) {
        return true;
    }
    if text.starts_with(['/', '\\']) {
        return has_path_head(text);
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    has_file_extension(text)
}

#[cfg(test)]
mod tests {
    use super::named_month_date_comma;

    #[test]
    fn technical_only_text_excludes_prose_before_between_and_after_literals() {
        for text in [
            "https://example.com/help?item=2",
            "GET /v1/openFile",
            r#""MINI KeyBoard.exe"; \Release (25)"#,
        ] {
            assert!(super::is_technical_only_text(text), "{text}");
        }
        for text in [
            r#"Open "MINI KeyBoard.exe""#,
            r#"\Release or \Default"#,
            "GET /v1/openFile failed",
            "SAVE",
            "10 cm",
        ] {
            assert!(!super::is_technical_only_text(text), "{text}");
        }
    }

    #[test]
    fn technical_literals_include_complete_quoted_file_names_and_exclude_numeric_ratios() {
        let text = r#"Ejecute “MINI KeyBoard.exe” en \Release; open "C:\Program Files\App\Report.txt". GET /v1/openFile; HP 12 /30"#;
        let values: Vec<_> = super::technical_literal_spans(text)
            .into_iter()
            .map(|(start, end)| &text[start..end])
            .collect();
        assert_eq!(
            values,
            [
                r"MINI KeyBoard.exe",
                r"\Release",
                r"C:\Program Files\App\Report.txt",
                "GET /v1/openFile"
            ]
        );
    }

    #[test]
    fn balanced_url_delimiters_keep_the_address_and_exclude_outer_prose() {
        for (source, expected) in [
            (
                "Open https://example.test/wiki/Thing_(game)",
                "https://example.test/wiki/Thing_(game)",
            ),
            (
                "See (https://example.test/wiki/Thing_(game))!",
                "https://example.test/wiki/Thing_(game)",
            ),
            (
                "See (https://example.test/wiki/Thing_(one_(two)))",
                "https://example.test/wiki/Thing_(one_(two))",
            ),
            ("See [http://[2001:db8::1]]", "http://[2001:db8::1]"),
            (
                "See (https://example.test/plain)",
                "https://example.test/plain",
            ),
        ] {
            let spans = super::technical_literal_spans(source);
            let start = source.find(expected).unwrap();
            assert_eq!(spans, [(start, start + expected.len())], "{source}");
        }
    }

    #[test]
    fn period_after_a_parenthesized_url_stays_outside_its_address() {
        for (source, expected) in [
            (
                "Open https://example.test/trailing.",
                "https://example.test/trailing.",
            ),
            (
                "Open https://example.test/wiki/Thing_(game).",
                "https://example.test/wiki/Thing_(game).",
            ),
            (
                "See (https://example.test/wiki/Thing_(game).",
                "https://example.test/wiki/Thing_(game).",
            ),
            (
                "See (https://example.test/wiki/Thing_(game)).",
                "https://example.test/wiki/Thing_(game)",
            ),
            (
                "See (https://example.test/trailing.).",
                "https://example.test/trailing.",
            ),
            (
                "See ((https://example.test/plain)).",
                "https://example.test/plain",
            ),
        ] {
            let start = source.find(expected).unwrap();
            assert_eq!(
                super::technical_literal_spans(source),
                [(start, start + expected.len())],
                "{source}",
            );
        }
    }

    #[test]
    fn http_method_and_target_form_one_literal_but_prose_and_separate_paths_do_not() {
        let input = "См. (GET /v1/openFile), PATCH https://api.example.test/items?q=abc; /alone.";
        let spans = |text: &str| {
            super::technical_literal_spans(text)
                .into_iter()
                .map(|(start, end)| text[start..end].to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            spans(input),
            [
                "GET /v1/openFile",
                "PATCH https://api.example.test/items?q=abc",
                "/alone"
            ]
        );
        assert_eq!(
            spans("POST\t/42/files/{name}, HEAD /v1/a$build."),
            ["POST\t/42/files/{name}", "HEAD /v1/a$build"]
        );
        for source in [
            "GET ready and HEAD home: /v1/openFile",
            "FORGET /v1/openFile",
            "get /v1/openFile",
            "GET\n/v1/openFile",
            "GET or POST: /v1/openFile",
        ] {
            assert_eq!(spans(source), ["/v1/openFile"], "{source}");
        }
        assert!(spans("GET / POST or HEAD HOME").is_empty());
    }

    #[test]
    fn unquoted_drive_paths_preserve_spaces_in_directories_and_stop_at_the_file() {
        let source = r"Read C:\manuals\macro custom keyboard\keys.json.";
        assert_eq!(super::technical_literal_spans(source), [(5, 47)]);

        let simple = r"Open C:\Program Files\app.exe now.";
        let ranges = super::technical_literal_spans(simple);
        assert_eq!(ranges, [(5, 29)]);

        let source = r"Сравните C:\old\one.json и D:/docs/Схема нового прибора/KEYS.JSON, затем продолжайте.";
        let values: Vec<_> = super::technical_literal_spans(source)
            .into_iter()
            .map(|(start, end)| &source[start..end])
            .collect();
        assert_eq!(
            values,
            [r"C:\old\one.json", "D:/docs/Схема нового прибора/KEYS.JSON"]
        );
    }

    #[test]
    fn path_detection_does_not_bridge_plain_prose_or_the_next_literal() {
        let cases: &[(&str, &[&str])] = &[
            (
                r"Read C:\tmp then open notes.json.",
                &[r"C:\tmp", "notes.json"],
            ),
            (
                r"Read C:\tmp then open child\notes.json.",
                &[r"C:\tmp", r"child\notes.json"],
            ),
            (
                r"Read C:\tmp. Then open child\notes.json.",
                &[r"C:\tmp", r"child\notes.json"],
            ),
            (
                r"Read C:\base\cache and D:\other\map.json.",
                &[r"C:\base\cache", r"D:\other\map.json"],
            ),
            (
                "Read C:\\base\\cache\nthen open child\\notes.json.",
                &[r"C:\base\cache", r"child\notes.json"],
            ),
            (
                r"Read C:\base\cache; then open child\notes.json.",
                &[r"C:\base\cache", r"child\notes.json"],
            ),
            (
                r"Read C:\base\a.json then open child\notes.json.",
                &[r"C:\base\a.json", r"child\notes.json"],
            ),
            (
                r"Read C:\base\macro custom keyboard\keys.json5.",
                &[r"C:\base\macro"],
            ),
        ];
        for &(text, expected) in cases {
            let actual: Vec<_> = super::technical_literal_spans(text)
                .into_iter()
                .map(|(start, end)| &text[start..end])
                .collect();
            assert_eq!(actual, expected, "{text}");
        }
    }

    #[test]
    fn numeric_passthrough_requires_bounded_digits_without_any_language_words() {
        for text in [
            "198-5130",
            "002-03",
            "35%",
            "+25",
            "−25",
            "1.234,56",
            " 30 30 ",
            "١٢٫٣٤",
            "۴۲٪",
            "१२/३०",
        ] {
            assert!(super::is_numeric_only_text(text), "{text}");
        }
        for text in [
            "",
            " \t",
            "---",
            "Call 198-5130",
            "Урон 25",
            "伤害25",
            "المجموع ١٢",
            "कुल १२",
            "id002-03",
            "25s",
        ] {
            assert!(!super::is_numeric_only_text(text), "{text}");
        }
        assert!(!super::is_numeric_only_text(
            &"1".repeat(rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES + 1)
        ));
    }

    #[test]
    fn named_month_date_comma_requires_date_context_and_safe_year_boundary() {
        for text in [
            "February 10,2026",
            "February 10,2026.",
            "February 10,2026; next",
        ] {
            assert!(named_month_date_comma(text, 9, 11), "{text}");
        }
        for text in [
            "February 10,2026%",
            "February 10,2026s",
            "February 10,2026/1",
            "February 10,2026.1",
            "February 10,2026+1",
            "February 10,2026−1",
            "February 10,2026_1",
            "February 10,20261",
        ] {
            assert!(!named_month_date_comma(text, 9, 11), "{text}");
        }
        assert!(!named_month_date_comma("Cost 10,2026", 5, 7));
    }

    #[test]
    fn named_month_date_comma_rejects_invalid_byte_offsets_without_panicking() {
        let text = "February 10,2026";
        for (start, comma) in [(12, 11), (9, 12), (usize::MAX, 11), (9, usize::MAX)] {
            assert!(!named_month_date_comma(text, start, comma));
        }
        assert!(!named_month_date_comma("Февраль 10,2026", 1, 16));
    }
}
