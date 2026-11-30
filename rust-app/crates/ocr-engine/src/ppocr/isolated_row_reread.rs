use std::sync::Arc;

use rust_protocol::OcrLine;

use super::{
    CancellationToken, CroppedLine, FamilyRecognition, ModelFamily, OcrError, PpOcrAdapter,
    confidence_milli, is_latin_family,
};

const MAX_ISOLATED_ROWS: usize = 4;
const MIN_ALTERNATE_CONFIDENCE: u16 = 970;
const MIN_ISOLATED_CONFIDENCE: u16 = 980;

impl PpOcrAdapter {
    pub(super) fn reread_isolated_rows(
        &self,
        crops: &[CroppedLine],
        selected: &mut [Option<(ModelFamily, OcrLine)>],
        readings: &[(ModelFamily, FamilyRecognition)],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        // The recognizer pads an entire batch together. Reading the same crop
        // alone changes that context without modifying any source pixels.
        let mut attempts = 0;
        for (index, (crop, selected)) in crops.iter().zip(selected).enumerate() {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let Some((family, line)) = selected else {
                continue;
            };
            if !is_latin_family(*family) || line.ocr_readings_disagree {
                continue;
            }
            let Some(expected) = alternate_reading(line, readings, index) else {
                continue;
            };
            attempts += 1;
            let mut confidence = line.confidence_milli;
            for verifier in [ModelFamily::Latin, ModelFamily::English] {
                let result =
                    self.read_images(verifier, vec![Arc::clone(&crop.image)], cancellation);
                match result {
                    Ok(reading) => match isolated_confidence(&reading, expected) {
                        Some(confirmed) => confidence = confidence.min(confirmed),
                        None => {
                            confidence = 0;
                            break;
                        }
                    },
                    Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                    Err(_) => {
                        confidence = 0;
                        break;
                    }
                }
            }
            if confidence > 0 {
                line.text = expected.to_owned();
                line.confidence_milli = confidence;
            }
            if attempts == MAX_ISOLATED_ROWS {
                break;
            }
        }
        Ok(())
    }
}

fn alternate_reading<'a>(
    line: &OcrLine,
    readings: &'a [(ModelFamily, FamilyRecognition)],
    index: usize,
) -> Option<&'a str> {
    let mut alternate = None;
    for (_, family) in readings
        .iter()
        .filter(|(family, _)| is_latin_family(*family))
    {
        let Some(other) = family.lines.get(index).and_then(Option::as_ref) else {
            continue;
        };
        if other.bounds != line.bounds
            || other.quad != line.quad
            || other.confidence_milli < MIN_ALTERNATE_CONFIDENCE
            || other.ocr_readings_disagree
            || !supported_edit(&line.text, &other.text)
        {
            continue;
        }
        if alternate.is_some_and(|previous| previous != other.text) {
            return None;
        }
        alternate = Some(other.text.as_str());
    }
    alternate
}

fn isolated_confidence(reading: &[(String, f32)], expected: &str) -> Option<u16> {
    let [(text, confidence)] = reading else {
        return None;
    };
    let confidence = confidence_milli(Some(*confidence));
    (text == expected && confidence >= MIN_ISOLATED_CONFIDENCE).then_some(confidence)
}

fn supported_edit(original: &str, expected: &str) -> bool {
    if let Some(word) = original.strip_suffix(')')
        && word == expected
        && (3..=8).contains(&word.len())
        && word.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return true;
    }
    if original.chars().count() != expected.chars().count() {
        return false;
    }
    let mut changes = original
        .chars()
        .zip(expected.chars())
        .filter(|(a, b)| a != b);
    matches!(changes.next(), Some((old, new)) if same_latin_letter(old, new))
        && changes.next().is_none()
}

fn same_latin_letter(old: char, ascii: char) -> bool {
    if !ascii.is_ascii_alphabetic() || old.is_uppercase() != ascii.is_ascii_uppercase() {
        return false;
    }
    // Restrict this retry to Latin letters with common standalone accents.
    // Ligatures and letters with a different base require a different check.
    let variants = match ascii.to_ascii_lowercase() {
        'a' => "àáâãäåāăąǎ",
        'c' => "çćĉċč",
        'e' => "èéêëēĕėęě",
        'i' => "ìíîïĩīĭįǐ",
        'n' => "ñńņň",
        'o' => "òóôõöōŏőǒ",
        's' => "śŝşš",
        'u' => "ùúûüũūŭůűųǔ",
        'y' => "ýÿŷȳ",
        'z' => "źżž",
        _ => return false,
    };
    let mut lower = old.to_lowercase();
    lower.next().is_some_and(|letter| variants.contains(letter)) && lower.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_replacements_to_one_supported_edit() {
        assert!(supported_edit(
            "Dimensiōns: 148*117*72*35mm",
            "Dimensions: 148*117*72*35mm"
        ));
        assert!(supported_edit("light)", "light"));
        assert!(!supported_edit("Indicatōr", "IndicatAr"));
        assert!(!supported_edit("ŌK", "oK"));
        assert!(!supported_edit("Dimensiōns: 148mm", "Dimensions: 147mm"));
        assert!(!supported_edit("+_aluminum", "+ aluminum"));
        assert!(!supported_edit("(light)", "(light"));
        assert!(!supported_edit("1)", "1"));
        assert!(!supported_edit("long alpha)", "long alpha"));
        assert!(!supported_edit("light))", "light)"));
    }

    #[test]
    fn requires_the_exact_full_isolated_reading_with_high_confidence() {
        let expected = "Dimensions: 148*117*72*35mm";
        assert_eq!(
            isolated_confidence(&[(expected.into(), 0.987)], expected),
            Some(987)
        );
        assert_eq!(
            isolated_confidence(&[(expected.into(), 0.979)], expected),
            None
        );
        assert_eq!(
            isolated_confidence(&[("Dimensions".into(), 1.0)], expected),
            None
        );
        assert_eq!(
            isolated_confidence(&[("Dimensiōns: 148*117*72*35mm".into(), 1.0)], expected),
            None
        );
    }
}
