//! Letters such as č, ł, ş or ß are missing in the English model. It leaves
//! them out, or puts a similar letter there, with full confidence: "Zrušit"
//! becomes "Zruit". Its score therefore cannot show that a line needs the Latin
//! model, and the Latin score cannot win by comparison.

use rust_protocol::OcrLine;

use super::{
    CancellationToken, CroppedLine, FamilyRecognition, ModelFamily, OcrError, PpOcrAdapter,
    words_with_spans,
};

/// A changed word is worse than a missing mark, so the Latin model must be sure.
const MIN_LATIN_CONFIDENCE: u16 = 950;

/// Nearly every long line of a language with such letters contains one, so a
/// small sample keeps plain English screens fast.
const SAMPLE_LINES: usize = 8;

/// The letters that the Latin model writes, grouped by the plain letter that
/// the other models print for them.
const MARKED_LETTERS: [(char, &str); 21] = [
    ('a', "àáâãäåāăą"),
    ('b', "ß"),
    ('c', "çćĉċč"),
    ('d', "ďđð"),
    ('e', "èéêëēĕėęě"),
    ('f', "ł"),
    ('g', "ĝğġģ"),
    ('h', "ĥħ"),
    ('i', "ìíîïĩīĭįı"),
    ('j', "ĵ"),
    ('k', "ķ"),
    ('l', "ĺļľŀłı"),
    ('n', "ñńņňŋ"),
    ('o', "òóôõöøōŏőơ"),
    ('r', "ŕŗř"),
    ('s', "śŝşšșß"),
    ('t', "ţťŧțł"),
    ('u', "ùúûüũūŭůűųư"),
    ('w', "ŵ"),
    ('y', "ýÿŷ"),
    ('z', "źżž"),
];

/// Letters that only look alike. At the edge of a word such a pair is more often
/// a misreading: "the" becomes "łhe", "USB" becomes "USß". The small letters of
/// "Spab" and "yapi" are the usual reading of "Spaß" and "yapı" instead.
const LOOKALIKES: [(char, char); 7] = [
    ('B', 'ß'),
    ('f', 'ł'),
    ('F', 'Ł'),
    ('t', 'ł'),
    ('T', 'Ł'),
    ('l', 'ı'),
    ('I', 'ı'),
];

/// How a Latin reading differs from the other one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Marks on letters, or a letter that was missing between two others.
    Inner,
    /// Also a new or merely similar letter at the edge of a word. Dirt beside a
    /// word looks like one, so the line needs an inner change as well.
    Edge,
}

impl PpOcrAdapter {
    /// Puts back the letters that only the Latin model knows. A preferred Latin
    /// language already has a reading of every line. Otherwise the Latin model
    /// reads a sample, and the remaining lines only when the sample needed it.
    pub(super) fn restore_extended_latin(
        &self,
        crops: &[CroppedLine],
        readings: &[(ModelFamily, FamilyRecognition)],
        lines: &mut [Option<(ModelFamily, OcrLine)>],
        (width, height): (u32, u32),
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let preferred = |family| {
            readings
                .iter()
                .find_map(|(read, reading)| (*read == family).then_some(reading))
        };
        if let Some(latin) = preferred(ModelFamily::Latin) {
            for (slot, latin) in lines.iter_mut().zip(&latin.lines) {
                restore_line(slot, latin.as_ref());
            }
            return Ok(());
        }
        if preferred(ModelFamily::English).is_none() {
            return Ok(());
        }
        let mut sample = lines_by_need(readings, lines);
        // One odd word on a whole screen is a misreading rather than a language.
        let needed = if sample.len() > 2 { 2 } else { 1 };
        let rest = sample.split_off(SAMPLE_LINES.min(sample.len()));
        for (batch, needed) in [(sample, needed), (rest, 1)] {
            let batch_crops = batch
                .iter()
                .map(|&index| crops[index].clone())
                .collect::<Vec<_>>();
            let latin = match self.recognize_family(
                ModelFamily::Latin,
                &batch_crops,
                width,
                height,
                cancellation,
            ) {
                Ok(latin) => latin,
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                // A missing auxiliary recognizer must not discard the result.
                Err(_) => return Ok(()),
            };
            let restored = batch
                .into_iter()
                .zip(&latin.lines)
                .filter_map(|(index, latin)| {
                    let mut slot = lines[index].clone();
                    restore_line(&mut slot, latin.as_ref()).then_some((index, slot))
                })
                .collect::<Vec<_>>();
            if restored.len() < needed {
                break;
            }
            for (index, slot) in restored {
                lines[index] = slot;
            }
        }
        Ok(())
    }
}

/// The lines that can miss a Latin letter. A mark that the English model does
/// know, or models that disagree, suggest another language; after these the
/// longest lines have the best chance to contain such a letter.
fn lines_by_need(
    readings: &[(ModelFamily, FamilyRecognition)],
    lines: &[Option<(ModelFamily, OcrLine)>],
) -> Vec<usize> {
    let mut candidates = lines
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| {
            let (_, line) = slot.as_ref()?;
            let letters = latin_letters(&line.text).filter(|&count| count >= 2)?;
            let marked = line.text.chars().any(is_marked);
            let disputed = readings.iter().any(|(_, reading)| {
                reading.lines[index].as_ref().is_some_and(|other| {
                    other.text != line.text && latin_letters(&other.text).is_some()
                })
            });
            Some((index, marked || disputed, letters))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|&(_, suggested, letters)| std::cmp::Reverse((suggested, letters)));
    candidates.into_iter().map(|(index, ..)| index).collect()
}

fn restore_line(slot: &mut Option<(ModelFamily, OcrLine)>, latin: Option<&OcrLine>) -> bool {
    let (Some((family, line)), Some(latin)) = (slot, latin) else {
        return false;
    };
    if *family == ModelFamily::Latin || latin.confidence_milli < MIN_LATIN_CONFIDENCE {
        return false;
    }
    let Some(text) = with_extended_letters(&line.text, &latin.text) else {
        return false;
    };
    *family = ModelFamily::Latin;
    line.text = text;
    line.confidence_milli = line.confidence_milli.min(latin.confidence_milli);
    true
}

/// `read` with the marked words of the Latin reading, or `None` when that adds
/// no letter that the English model lacks. A word changes only where both
/// models agree on every plain letter and digit.
///
/// A new letter at the edge of a word needs a clearer sign in the same line.
fn with_extended_letters(read: &str, latin: &str) -> Option<String> {
    let words = words_with_spans(read).collect::<Vec<_>>();
    let latin_words = latin.split_whitespace().collect::<Vec<_>>();
    if words.len() != latin_words.len() {
        // A missing letter can also take a word or a word gap with it.
        return (latin.chars().any(is_extended) && marks_added(read, latin) == Some(Change::Inner))
            .then(|| latin.to_owned());
    }
    let changes = words
        .into_iter()
        .zip(latin_words)
        .filter(|(_, latin_word)| latin_word.chars().any(is_marked))
        .filter_map(|((range, word), latin_word)| {
            Some((range, latin_word, marks_added(word, latin_word)?))
        })
        .collect::<Vec<_>>();
    let certain = changes
        .iter()
        .any(|(_, word, change)| *change == Change::Inner && word.chars().any(is_extended));
    if !certain {
        return None;
    }
    let mut text = read.to_owned();
    for (range, latin_word, _) in changes.into_iter().rev() {
        text.replace_range(range, latin_word);
    }
    Some(text)
}

/// `None` when the readings differ by more than marks.
fn marks_added(read: &str, latin: &str) -> Option<Change> {
    let read = read
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<Vec<_>>();
    if read.is_empty() || latin_letters(latin).is_none() {
        return None;
    }
    let latin = latin.chars().collect::<Vec<_>>();
    // For each position of `read` that the letters of `latin` so far can end
    // at: the mildest change that leads there.
    let mut reached = vec![None::<Change>; read.len() + 1];
    reached[0] = Some(Change::Inner);
    let milder = |slot: &mut Option<Change>, change: Change| {
        if *slot != Some(Change::Inner) {
            *slot = Some(change);
        }
    };
    for (index, &letter) in latin.iter().enumerate() {
        if !letter.is_alphanumeric() {
            continue;
        }
        let inside = |neighbour: Option<&char>| neighbour.is_some_and(|c| c.is_alphanumeric());
        let at_edge = !inside(index.checked_sub(1).and_then(|index| latin.get(index)))
            || !inside(latin.get(index + 1));
        let mut next = vec![None; reached.len()];
        for (position, change) in reached.iter().enumerate() {
            let Some(change) = *change else { continue };
            if is_marked(letter) {
                milder(
                    &mut next[position],
                    if at_edge { Change::Edge } else { change },
                );
            }
            if let Some(&other) = read.get(position)
                && same_letter(other, letter)
            {
                let unsure = at_edge && LOOKALIKES.contains(&(other, letter));
                milder(
                    &mut next[position + 1],
                    if unsure { Change::Edge } else { change },
                );
            }
        }
        reached = next;
    }
    reached[read.len()]
}

fn same_letter(read: char, latin: char) -> bool {
    let (read, latin) = (lower(read), lower(latin));
    let prints_as = |plain: char| {
        plain == latin
            || MARKED_LETTERS
                .iter()
                .any(|&(letter, marked)| letter == plain && marked.contains(latin))
    };
    prints_as(read)
        || MARKED_LETTERS
            .iter()
            .any(|&(letter, marked)| marked.contains(read) && prints_as(letter))
}

fn lower(letter: char) -> char {
    letter.to_lowercase().next().unwrap_or(letter)
}

/// The number of letters, or `None` when one belongs to another script.
fn latin_letters(text: &str) -> Option<usize> {
    text.chars()
        .filter(|c| c.is_alphabetic())
        .try_fold(0, |count, letter| {
            (letter.is_ascii() || matches!(letter as u32, 0x00c0..=0x024f | 0x1e00..=0x1eff))
                .then_some(count + 1)
        })
}

fn is_marked(letter: char) -> bool {
    !letter.is_ascii() && letter.is_alphabetic()
}

/// A letter that the dictionary of the English model does not contain. That
/// dictionary has the Latin-1 letters except ß.
fn is_extended(letter: char) -> bool {
    letter == 'ß' || (letter as u32 >= 0x0100 && letter.is_alphabetic())
}

#[cfg(test)]
mod tests {
    use rust_protocol::{OcrLine, PhysicalRect};

    use super::{
        FamilyRecognition, ModelFamily, lines_by_need, restore_line, with_extended_letters,
    };

    fn line(text: &str, confidence_milli: u16) -> Option<OcrLine> {
        Some(OcrLine {
            text: text.to_owned(),
            bounds: PhysicalRect {
                x: 0,
                y: 0,
                width: 100,
                height: 20,
            },
            quad: None,
            confidence_milli,
            ocr_readings_disagree: false,
        })
    }

    #[test]
    fn letters_missing_in_the_english_model_come_back() {
        // Real readings of the installed models for the same pixels.
        for (read, latin, restored) in [
            ("Zruit", "Zrušit", "Zrušit"),
            (
                "Cislo are 4521-B",
                "Číslo šarže 4521-B",
                "Číslo šarže 4521-B",
            ),
            ("Nastaveníútu", "Nastavení účtu", "Nastavení účtu"),
            (
                "Prosze wprowadzi prawidtowy adres e-mail.",
                "Proszę wprowadzić prawidłowy adres e-mail.",
                "Proszę wprowadzić prawidłowy adres e-mail.",
            ),
            (
                "Iik hizi yaklaik 300 000 km/s",
                "Işık hizi yaklaşık 300 000 km/s",
                "Işık hizi yaklaşık 300 000 km/s",
            ),
            (
                "Die StraBe ist geschlossen.",
                "Die Straße ist geschlossen.",
                "Die Straße ist geschlossen.",
            ),
            ("Viel Spab", "Viel Spaß", "Viel Spaß"),
            // The Latin model misread one other word of this line.
            (
                "Dkujeme za Vá nákup v naem obchod",
                "Děkujeme za Váš nákup ν našem obchod",
                "Děkujeme za Váš nákup v našem obchod",
            ),
        ] {
            assert_eq!(
                with_extended_letters(read, latin).as_deref(),
                Some(restored),
                "{read}"
            );
        }
    }

    #[test]
    fn plain_and_contradicting_readings_stay_unchanged() {
        for (read, latin) in [
            (
                "I'll wait: S3 arn:aws:s3:::x",
                "l'll wait: S3 arn:aws:s3::x",
            ),
            // Only letters that the English model knows as well.
            ("café, naïve, résumé", "cafe, naïve, résumè"),
            ("Save changes", "Saše changes"),
            ("Nr A1234", "Nr Ą1284"),
            ("—", "ž"),
            ("Открыть файл", "Otkrýť fajl"),
            ("ohm", "Ωhm"),
            // Dirt beside a plain word, read as one more letter.
            ("the file", "the fileł"),
            ("open", "įopen"),
            ("Step 1", "Step ı"),
            // Similar letters at the edge of a plain word.
            ("the USB port", "łhe USß port"),
            ("I see", "ı see"),
        ] {
            let restored = with_extended_letters(read, latin);
            assert!(
                restored.is_none(),
                "{read} became {}",
                restored.unwrap_or_default()
            );
        }
    }

    #[test]
    fn only_a_confident_latin_reading_replaces_a_line() {
        let mut slot = line("Zruit", 1000).map(|line| (ModelFamily::English, line));
        assert!(!restore_line(&mut slot, line("Zrušit", 949).as_ref()));
        assert!(!restore_line(&mut slot, None));
        assert!(restore_line(&mut slot, line("Zrušit", 997).as_ref()));
        let (family, restored) = slot.unwrap();
        assert_eq!(family, ModelFamily::Latin);
        assert_eq!(
            (restored.text.as_str(), restored.confidence_milli),
            ("Zrušit", 997)
        );
        assert!(!restore_line(&mut None, line("Zrušit", 997).as_ref()));
    }

    #[test]
    fn the_sample_starts_with_lines_that_do_not_look_english() {
        let english = [
            line("A long sentence in plain English", 990),
            line("Zapisz i wyjd", 988),
            line("Открыть файл README.md", 960),
            line("Dobry den prosím", 984),
            line("12:30", 999),
            None,
            line("Cancel", 990),
        ];
        let slavic = [
            line("A long sentence in plain English", 980),
            line("Zapisz i wyjdz", 960),
            line("Открыть файл README.md", 990),
            line("Dobry den prosím", 900),
            line("12:30", 999),
            None,
            line("Сапсеl", 700),
        ];
        let lines = english
            .iter()
            .cloned()
            .map(|line| line.map(|line| (ModelFamily::English, line)))
            .collect::<Vec<_>>();
        let reading = |lines: &[Option<OcrLine>]| FamilyRecognition {
            lines: lines.to_vec(),
            average_confidence: 0.9,
        };
        let readings = [
            (ModelFamily::English, reading(&english)),
            (ModelFamily::EasternSlavic, reading(&slavic)),
        ];
        assert_eq!(lines_by_need(&readings, &lines), [3, 1, 0, 6]);
    }
}
