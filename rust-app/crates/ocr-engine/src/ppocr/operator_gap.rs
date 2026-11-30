use std::{collections::HashSet, ops::Range, sync::Arc};

use image::{Rgb, RgbImage, imageops};
use oar_ocr::oarocr::{EdgeProcessor, TextCroppingProcessor};
use rust_protocol::{OcrLine, PhysicalRect};

use super::{
    CancellationToken, CroppedLine, FamilyRecognition, ModelFamily, OcrError, PpOcrAdapter,
    mixed_word_geometry::word_x_range,
};

const MAX_OPERATOR_REREADS: usize = 2;
const STRONG_INK: u8 = 85;

type Reading = Option<(ModelFamily, OcrLine)>;
type Pixel = (u32, u32);

impl PpOcrAdapter {
    pub(super) fn reread_operator_gaps(
        &self,
        image: &RgbImage,
        crops: &[CroppedLine],
        lines: &mut [Reading],
        readings: &[(ModelFamily, FamilyRecognition)],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let mut attempts = 0;
        for (index, crop) in crops.iter().enumerate().take(lines.len().saturating_sub(1)) {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let (Some((_, row)), Some((_, below))) = (&lines[index], &lines[index + 1]) else {
                continue;
            };
            let Some((expected, operator_index)) = proposed_row(row, readings, index) else {
                continue;
            };
            let Some((paper, mask)) =
                operator_gap_mask(image, row, below, expected, operator_index)
            else {
                continue;
            };
            attempts += 1;
            match self.confirm_operator_gap(image, crop, expected, paper, &mask, cancellation) {
                Ok(Some(confidence)) => {
                    if let Some((_, row)) = &mut lines[index] {
                        expected.clone_into(&mut row.text);
                        row.confidence_milli = row.confidence_milli.min(confidence);
                    }
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                _ => {}
            }
            if attempts == MAX_OPERATOR_REREADS {
                break;
            }
        }
        Ok(())
    }

    fn confirm_operator_gap(
        &self,
        image: &RgbImage,
        crop: &CroppedLine,
        expected: &str,
        paper: Rgb<u8>,
        mask: &[Pixel],
        cancellation: &CancellationToken,
    ) -> Result<Option<u16>, OcrError> {
        let read = |family, crop: &CroppedLine| -> Result<Option<OcrLine>, OcrError> {
            Ok(self
                .recognize_family(
                    family,
                    std::slice::from_ref(crop),
                    image.width(),
                    image.height(),
                    cancellation,
                )?
                .lines
                .into_iter()
                .next()
                .flatten())
        };
        let raw = read(ModelFamily::Latin, crop)?;
        if !raw.is_some_and(|row| {
            row.confidence_milli >= 930 && inserted_underscore(&row.text, expected).is_some()
        }) {
            return Ok(None);
        }
        let mut masked = image.clone();
        for &(x, y) in mask {
            masked.put_pixel(x, y, paper);
        }
        // Keep the original detector coordinates and rectification for both readings.
        let Some(rectified) = TextCroppingProcessor::new(true)
            .process((Arc::new(masked), vec![crop.bounds.clone()]))
            .map_err(|_| OcrError::Engine)?
            .into_iter()
            .next()
            .flatten()
        else {
            return Ok(None);
        };
        let clean = CroppedLine {
            bounds: crop.bounds.clone(),
            image: rectified,
        };
        let mut confidence = u16::MAX;
        for family in [ModelFamily::English, ModelFamily::Latin] {
            let Some(row) = read(family, &clean)? else {
                return Ok(None);
            };
            if row.text != expected || row.confidence_milli < 950 {
                return Ok(None);
            }
            confidence = confidence.min(row.confidence_milli);
        }
        Ok(Some(confidence))
    }
}

fn proposed_row<'a>(
    row: &OcrLine,
    families: &'a [(ModelFamily, FamilyRecognition)],
    index: usize,
) -> Option<(&'a str, usize)> {
    if row.ocr_readings_disagree || !row.text.contains("_") {
        return None;
    }
    let mut expected = None;
    for (_, family) in families {
        let Some(reading) = family.lines.get(index).and_then(Option::as_ref) else {
            continue;
        };
        if reading.bounds != row.bounds
            || reading.quad != row.quad
            || reading.confidence_milli < 930
        {
            continue;
        }
        let Some(operator_index) = inserted_underscore(&row.text, &reading.text) else {
            continue;
        };
        let candidate = (reading.text.as_str(), operator_index);
        if expected.is_some_and(|different| different != candidate) {
            return None;
        }
        expected = Some(candidate);
    }
    expected
}

/// The lines must differ only by an underscore (and its adjoining whitespace)
/// between a separated '+' and a plain word.
fn inserted_underscore(observed: &str, expected: &str) -> Option<usize> {
    if !observed.is_ascii() || !expected.is_ascii() {
        return None;
    }
    let (prefix, suffix) = expected.split_once(" + ")?;
    if suffix.contains(" + ") {
        return None;
    }
    let word = suffix.split_ascii_whitespace().next()?;
    if !(3..=24).contains(&word.len()) || !word.bytes().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let after_plus = observed.strip_prefix(prefix)?.strip_prefix(" +")?;
    let after_underscore = after_plus
        .strip_prefix(' ')
        .unwrap_or(after_plus)
        .strip_prefix('_')?;
    if after_underscore
        .strip_prefix(' ')
        .unwrap_or(after_underscore)
        != suffix
    {
        return None;
    }
    let word_index = prefix.split_ascii_whitespace().count();
    (word_index > 0).then_some(word_index)
}

fn operator_gap_mask(
    image: &RgbImage,
    row: &OcrLine,
    below: &OcrLine,
    expected: &str,
    operator_index: usize,
) -> Option<(Rgb<u8>, Vec<Pixel>)> {
    if !upright(row, image) || !upright(below, image) {
        return None;
    }
    let area = row.bounds;
    let (left, top, width, height) = (area.x as u32, area.y as u32, area.width, area.height);
    let paper = *image.get_pixel(left, top + height / 2);
    let inset = height / 5;
    let core_height = height - 2 * inset;
    let core = imageops::crop_imm(image, left, top + inset, width, core_height);
    let mut projection = RgbImage::from_pixel(width, core_height + 4, paper);
    imageops::replace(&mut projection, &*core, 0, 2);
    let word_count = expected.split_ascii_whitespace().count();
    if !(3..=64).contains(&word_count) {
        return None;
    }
    let split = left + word_x_range(&projection, word_count, operator_index)?.end;
    let clear_column = |x| {
        (top + inset..top + height - inset).all(|y| contrast(*image.get_pixel(x, y), paper) < 64)
    };
    let gap_start = (left..split)
        .rev()
        .take_while(|&x| clear_column(x))
        .last()
        .unwrap_or(split);
    let gap_end = (split..left + width)
        .find(|&x| !clear_column(x))
        .unwrap_or(left + width);
    if !(4..=height / 2).contains(&(gap_end - gap_start))
        || (top + inset..top + height - inset)
            .any(|y| contrast(*image.get_pixel(split, y), paper) > 16)
    {
        return None;
    }
    let mask = lower_line_strokes(image, area, below.bounds, gap_start..gap_end, paper)?;
    Some((paper, mask))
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

fn lower_line_strokes(
    image: &RgbImage,
    row: PhysicalRect,
    below: PhysicalRect,
    gap: Range<u32>,
    paper: Rgb<u8>,
) -> Option<Vec<Pixel>> {
    let top = row.y as u32;
    let middle = top + row.height / 2;
    let bottom = top + row.height;
    let seed = below.y as u32 + below.height / 2;
    let lower_edge = bottom - row.height / 4;
    let below_left = below.x as u32;
    let below_right = below_left + below.width;
    if below.y as u32 >= bottom
        || !(bottom..=middle + row.height * 3 / 2).contains(&seed)
        || gap.start < below_left
        || gap.end > below_right
    {
        return None;
    }
    let left = gap.start.saturating_sub(row.height / 2).max(below_left);
    let right = (gap.end + row.height / 2).min(below_right);
    let strong = (middle..=seed)
        .flat_map(|y| (left..right).map(move |x| (x, y)))
        .filter(|&(x, y)| contrast(*image.get_pixel(x, y), paper) >= STRONG_INK)
        .collect::<HashSet<_>>();
    let mut connected = strong
        .iter()
        .filter(|&&(_, y)| y == seed)
        .copied()
        .collect::<HashSet<_>>();
    let mut frontier = connected.iter().copied().collect::<Vec<_>>();
    while let Some(pixel) = frontier.pop() {
        for candidate in neighbours(pixel) {
            if strong.contains(&candidate) && connected.insert(candidate) {
                frontier.push(candidate);
            }
        }
    }
    if connected.iter().any(|&(_, y)| y < lower_edge) {
        return None; // The borrowed strokes are not separate from the text body.
    }
    let mask = connected
        .into_iter()
        .filter(|&(x, y)| gap.contains(&x) && y < bottom)
        .collect::<Vec<_>>();
    let first = mask.iter().map(|&(_, y)| y).min()?;
    if mask.len() < 2
        || (gap.start..gap.end).any(|x| contrast(*image.get_pixel(x, first - 1), paper) > 16)
    {
        return None;
    }
    // Even a faint, independent mark in the gap can be a real underscore.
    for y in top..bottom {
        for x in gap.clone() {
            let strength = contrast(*image.get_pixel(x, y), paper);
            let interior = x > gap.start && x + 1 < gap.end;
            if (strength >= STRONG_INK || (interior && strength > 16))
                && !mask.contains(&(x, y))
                && !(strength < STRONG_INK && neighbours((x, y)).any(|pixel| mask.contains(&pixel)))
            {
                return None;
            }
        }
    }
    Some(mask)
}

fn neighbours((x, y): Pixel) -> impl Iterator<Item = Pixel> {
    (x.saturating_sub(1)..=x + 1)
        .flat_map(move |nx| (y.saturating_sub(1)..=y + 1).map(move |ny| (nx, ny)))
}

fn contrast(a: Rgb<u8>, b: Rgb<u8>) -> u8 {
    a.0.into_iter()
        .zip(b.0)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_operator_gap_may_change() {
        let expected = "Material: ABS + aluminum alloy";
        assert_eq!(
            inserted_underscore("Material: ABS +_aluminum alloy", expected),
            Some(2)
        );
        assert_eq!(
            inserted_underscore("Material: ABS + _aluminum alloy", expected),
            Some(2)
        );
        assert!(
            inserted_underscore(
                "Material: ABS +_aluminum alloy",
                "Material: ABS + aluminum knob"
            )
            .is_none()
        );
        assert!(
            inserted_underscore(
                "Material: ABS +_aluminum alloy",
                "Material: ABS +aluminum alloy"
            )
            .is_none()
        );
        assert!(
            inserted_underscore("Material: ABS +_A_5 alloy", "Material: ABS + A_5 alloy").is_none()
        );
        assert!(
            inserted_underscore(
                "Material: ABS +_aluminum + steel",
                "Material: ABS + aluminum + steel"
            )
            .is_none()
        );
    }

    #[test]
    fn lower_line_is_masked_but_independent_marks_are_preserved() {
        let paper = Rgb([255; 3]);
        let ink = Rgb([55; 3]);
        let row = PhysicalRect {
            x: 2,
            y: 2,
            width: 78,
            height: 20,
        };
        let below = PhysicalRect {
            x: 2,
            y: 17,
            width: 78,
            height: 20,
        };
        let gap = 35..42;
        let mut image = RgbImage::from_pixel(82, 40, paper);
        for y in 20..=27 {
            for x in 37..40 {
                image.put_pixel(x, y, ink);
            }
        }
        let mut mask = lower_line_strokes(&image, row, below, gap.clone(), paper).unwrap();
        mask.sort_unstable();
        assert_eq!(
            mask,
            vec![(37, 20), (37, 21), (38, 20), (38, 21), (39, 20), (39, 21)]
        );

        for mark in [ink, Rgb([205; 3])] {
            let mut with_underscore = image.clone();
            for x in 36..41 {
                with_underscore.put_pixel(x, 16, mark);
            }
            assert!(lower_line_strokes(&with_underscore, row, below, gap.clone(), paper).is_none());
        }
        for y in 15..20 {
            image.put_pixel(38, y, ink);
        }
        assert!(lower_line_strokes(&image, row, below, gap, paper).is_none());
    }
}
