use std::ops::Range;

use image::{Rgb, RgbImage, imageops};
use rust_protocol::{OcrLine, PhysicalRect};

use super::{
    CancellationToken, FamilyRecognition, ModelFamily, OcrError, PpOcrAdapter,
    mixed_word_geometry::word_x_range, words_with_spans,
};

type Reading = Option<(ModelFamily, OcrLine)>;

impl PpOcrAdapter {
    pub(super) fn reread_words_with_neighbour_ink(
        &self,
        image: &RgbImage,
        lines: &mut [Reading],
        readings: &[(ModelFamily, FamilyRecognition)],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let mut windows = 0;
        for index in 1..lines.len() {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let (Some((_, row)), Some((_, prior))) = (&lines[index], &lines[index - 1]) else {
                continue;
            };
            let Some((position, bytes, expected)) = disputed(row, readings, index) else {
                continue;
            };
            let next = lines
                .get(index + 1)
                .and_then(Option::as_ref)
                .map(|(_, line)| line);
            let Some(word) = clean_word(image, prior, row, next, position) else {
                continue;
            };
            windows += 1;
            match self.confirm_clean_word(&word, &row.text[bytes.clone()], expected, cancellation) {
                Ok(true) => {
                    if let Some((_, row)) = &mut lines[index] {
                        row.text.replace_range(bytes, expected);
                    }
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                _ => {}
            }
            if windows == 4 {
                break;
            }
        }
        Ok(())
    }

    fn confirm_clean_word(
        &self,
        word: &WordCrops,
        original: &str,
        expected: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, OcrError> {
        let before = self.detect_lines(&word.original, cancellation)?;
        if before.len() != 1 {
            return Ok(false);
        }
        let raw = self.recognize_family(
            ModelFamily::Latin,
            &before,
            word.original.width(),
            word.original.height(),
            cancellation,
        )?;
        if !raw.lines[0]
            .as_ref()
            .is_some_and(|r| repeats_disputed_letter(&r.text, original, expected))
        {
            return Ok(false);
        }
        let image = &word.clean;
        let crops = self.detect_lines(image, cancellation)?;
        if crops.len() != 1 {
            return Ok(false);
        }
        // Require the inclusive Latin model as well: English can miss a genuine accent.
        for family in [ModelFamily::Latin, ModelFamily::English] {
            let reading =
                self.recognize_family(family, &crops, image.width(), image.height(), cancellation)?;
            if !reading.lines[0]
                .as_ref()
                .is_some_and(|r| r.text == expected && r.confidence_milli >= 950)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn one_letter_change(old: &str, new: &str) -> bool {
    let length = old.chars().count();
    if !(3..=24).contains(&length) || new.chars().count() != length || !new.is_ascii() {
        return false;
    }
    let mut changed = old.chars().zip(new.chars()).filter(|(a, b)| a != b);
    matches!(changed.next(), Some((a,b)) if ('\u{00c0}'..='\u{024f}').contains(&a)
        && a.is_alphabetic() && b.is_ascii_alphabetic())
        && changed.next().is_none()
}

fn repeats_disputed_letter(raw: &str, original: &str, expected: &str) -> bool {
    raw.chars().count() == original.chars().count()
        && raw
            .chars()
            .zip(original.chars().zip(expected.chars()))
            .all(|(read, (old, new))| {
                read == old || (old != new && read.to_lowercase().eq(old.to_lowercase()))
            })
}

fn disputed<'a>(
    row: &OcrLine,
    readings: &'a [(ModelFamily, FamilyRecognition)],
    index: usize,
) -> Option<(usize, Range<usize>, &'a str)> {
    if row.text.is_ascii() || row.ocr_readings_disagree {
        return None;
    }
    let words: Vec<_> = words_with_spans(&row.text).collect();
    if !(2..=64).contains(&words.len()) {
        return None;
    }
    let mut proposal = None;
    for (_, family) in readings {
        let Some(other) = family.lines.get(index).and_then(Option::as_ref) else {
            continue;
        };
        if other.bounds != row.bounds || other.quad != row.quad || other.confidence_milli < 930 {
            continue;
        }
        let rival: Vec<_> = other.text.split_whitespace().collect();
        if rival.len() != words.len() {
            continue;
        }
        let mut changes = words
            .iter()
            .zip(rival)
            .enumerate()
            .filter(|(_, ((_, a), b))| a != b);
        let Some((pos, ((range, old), new))) = changes.next() else {
            continue;
        };
        if changes.next().is_some() || !one_letter_change(old, new) {
            continue;
        }
        let candidate = (pos, range.clone(), new);
        if proposal
            .as_ref()
            .is_some_and(|previous| previous != &candidate)
        {
            return None;
        }
        proposal = Some(candidate);
    }
    proposal
}

fn upright(row: &OcrLine, image: &RgbImage) -> bool {
    let b = row.bounds;
    b.x >= 0
        && b.y >= 0
        && (12..=40).contains(&b.height)
        && (32..=1400).contains(&b.width)
        && b.x as u32 + b.width <= image.width()
        && b.y as u32 + b.height <= image.height()
        && row.quad.is_some_and(|q| {
            let [tl, tr, br, bl] = q.points;
            tl.x < tr.x
                && tl.y < bl.y
                && tl.x.abs_diff(bl.x) <= 2
                && tr.x.abs_diff(br.x) <= 2
                && tl.y.abs_diff(tr.y) <= 2
                && bl.y.abs_diff(br.y) <= 2
        })
}

pub(super) struct WordCrops {
    original: RgbImage,
    pub(super) clean: RgbImage,
    pub(super) projection: RgbImage,
    pub(super) clean_to_projection_y: i32,
}

pub(super) fn clean_word(
    image: &RgbImage,
    prior: &OcrLine,
    row: &OcrLine,
    next: Option<&OcrLine>,
    position: usize,
) -> Option<WordCrops> {
    if !upright(prior, image) || !upright(row, image) {
        return None;
    }
    let (a, b) = (prior.bounds, row.bounds);
    let (x, y, h) = (b.x as u32, b.y as u32, b.height);
    let middle = y + h / 2;
    let previous_middle = a.y as u32 + a.height / 2;
    if !(h / 2..=h * 3 / 2).contains(&middle.checked_sub(previous_middle)?) {
        return None;
    }
    let paper = *image.get_pixel(x, middle);
    let inset = h / 5;
    let core = imageops::crop_imm(image, x, y + inset, b.width, h - 2 * inset);
    let mut projection = RgbImage::from_pixel(b.width, h - 2 * inset + 4, paper);
    imageops::replace(&mut projection, &*core, 0, 2);
    let word = word_x_range(&projection, row.text.split_whitespace().count(), position)?;
    let word = x + word.start..x + word.end;
    if word.len() > 256 || word.start < a.x as u32 || word.end > a.x as u32 + a.width {
        return None;
    }
    // The measured word gaps should expose the same flat paper along the text body.
    if (y + inset..y + h - inset).any(|dy| {
        contrast(*image.get_pixel(word.start, dy), paper) > 16
            || contrast(*image.get_pixel(word.end - 1, dy), paper) > 16
    }) {
        return None;
    }
    let tip = previous_tip(image, word.clone(), a, b, paper)?;
    let mut end = y + h;
    if let Some(next) = next.filter(|n| upright(n, image)) {
        let n = next.bounds;
        let next_middle = n.y as u32 + n.height / 2;
        if n.x as u32 <= word.start && n.x as u32 + n.width >= word.end && next_middle > middle {
            end = end.min((middle + next_middle).div_ceil(2));
        }
    }
    let start = tip.saturating_sub(1).max(y);
    if tip + 1 >= middle || end <= middle {
        return None;
    }
    let native = imageops::crop_imm(image, word.start, start, word.end - word.start, end - start);
    let pad = h / 2 + 2;
    let mut patch = RgbImage::from_pixel(
        word.end - word.start + pad * 2,
        end - start + pad * 2,
        paper,
    );
    imageops::replace(&mut patch, &*native, i64::from(pad), i64::from(pad));
    // Both local readings get the same framing; only the verified previous-row pixels change.
    let original = patch.clone();
    for dy in pad..=pad + tip - start {
        for dx in pad..pad + word.end - word.start {
            patch.put_pixel(dx, dy, paper);
        }
    }
    Some(WordCrops {
        original,
        clean: patch,
        projection,
        clean_to_projection_y: start as i32 - pad as i32 - (y + inset) as i32 + 2,
    })
}

fn contrast(a: Rgb<u8>, b: Rgb<u8>) -> u8 {
    a.0.into_iter()
        .zip(b.0)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or(0)
}

/// Last strong pixel entering the word from the core of the line above.
/// Every significant pixel we would exclude must belong to that upper line.
fn previous_tip(
    image: &RgbImage,
    word: Range<u32>,
    prior: PhysicalRect,
    row: PhysicalRect,
    paper: Rgb<u8>,
) -> Option<u32> {
    let left = word.start.saturating_sub(row.height / 2);
    let right = (word.end + row.height / 2).min(image.width());
    let top = prior.y as u32;
    let seed = top + prior.height / 2;
    let cut = row.y as u32;
    let bottom = cut + row.height / 2 + 1;
    let width = (right - left) as usize;
    let at = |x: u32, y: u32| (y - top) as usize * width + (x - left) as usize;
    let mut states = vec![0u8; (bottom - top) as usize * width];
    let mut pending = Vec::new();
    for y in top..bottom {
        for x in left..right {
            if contrast(*image.get_pixel(x, y), paper) < 85 {
                continue;
            }
            let i = at(x, y);
            states[i] = 1;
            if y == seed && x >= prior.x as u32 && x < prior.x as u32 + prior.width {
                states[i] = 2;
                pending.push((x, y));
            }
        }
    }
    let mut tip = None;
    while let Some((x, y)) = pending.pop() {
        if word.contains(&x) && y >= cut {
            if y > cut + row.height / 3 {
                return None;
            } // connected to the current word
            tip = Some(tip.map_or(y, |old: u32| old.max(y)));
        }
        for ny in y.saturating_sub(1).max(top)..=(y + 1).min(bottom - 1) {
            for nx in x.saturating_sub(1).max(left)..=(x + 1).min(right - 1) {
                let i = at(nx, ny);
                if states[i] == 1 {
                    states[i] = 2;
                    pending.push((nx, ny));
                }
            }
        }
    }
    let tip = tip.filter(|tip| *tip >= cut + (row.height / 10).max(1))?;
    for y in cut..=tip {
        for x in word.clone() {
            let state = states[at(x, y)];
            if state == 2 || contrast(*image.get_pixel(x, y), paper) < 16 {
                continue;
            }
            // Soft antialiasing can touch both rows. Never flood it into a letter.
            if state == 1
                || !(y.saturating_sub(1).max(top)..=(y + 1).min(bottom - 1)).any(|ny| {
                    (x.saturating_sub(1).max(left)..=(x + 1).min(right - 1))
                        .any(|nx| states[at(nx, ny)] == 2)
                })
            {
                return None;
            }
        }
    }
    Some(tip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn only_a_descender_connected_to_the_previous_row_owns_the_upper_pixels() {
        let paper = Rgb([255; 3]);
        let ink = Rgb([35; 3]);
        let mut image = RgbImage::from_pixel(60, 40, paper);
        let previous = PhysicalRect {
            x: 4,
            y: 1,
            width: 48,
            height: 17,
        };
        let current = PhysicalRect {
            x: 4,
            y: 15,
            width: 48,
            height: 20,
        };
        for y in 8..=18 {
            image.put_pixel(22, y, ink);
        }
        for y in 23..30 {
            for x in 19..26 {
                image.put_pixel(x, y, ink);
            }
        }
        let tip = |im: &RgbImage| previous_tip(im, 12..36, previous, current, paper);
        assert_eq!(tip(&image), Some(18));
        let mut real_mark = image.clone();
        real_mark.put_pixel(28, 18, ink);
        assert_eq!(tip(&real_mark), None);
        let mut joined = image.clone();
        for y in 19..=23 {
            joined.put_pixel(22, y, ink);
        }
        assert_eq!(tip(&joined), None);
        for y in 8..15 {
            image.put_pixel(22, y, paper);
        }
        assert_eq!(tip(&image), None);
    }

    #[test]
    fn alternatives_must_preserve_every_other_letter_and_punctuation() {
        assert!(one_letter_change("ašB-C", "aSB-C"));
        assert!(one_letter_change("Indicatōr", "Indicator"));
        assert!(!one_letter_change("Größe", "Grosse"));
        assert!(!one_letter_change("šB-C", "SB+C"));
        assert!(!one_letter_change("USB-C", "usb-c"));
        assert!(!one_letter_change("descripción.", "descripción"));
        assert!(!one_letter_change("versión", "version2"));
        assert!(repeats_disputed_letter("UŠB-C", "UšB-C", "USB-C"));
        assert!(!repeats_disputed_letter("uŠB-C", "UšB-C", "USB-C"));
        assert!(!repeats_disputed_letter("USB-C", "UšB-C", "USB-C"));
    }
}
