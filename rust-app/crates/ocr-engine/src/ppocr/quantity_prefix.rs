use image::{RgbImage, Rgba, RgbaImage};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalRect};

use super::{CancellationToken, OcrError, PpOcrAdapter};

impl PpOcrAdapter {
    pub(super) fn reread_quantity_prefixes(
        &self,
        source: &RgbaImage,
        policy: &OcrLanguagePolicy,
        lines: &mut [OcrLine],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let mut attempts = 0;
        for line in lines {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let Some(expected) = expected_text(&line.text) else {
                continue;
            };
            let Some(proposal) = isolate(source, line) else {
                continue;
            };
            attempts += 1;
            let rgb = RgbImage::from_fn(proposal.patch.width(), proposal.patch.height(), |x, y| {
                let [r, g, b, _] = proposal.patch.get_pixel(x, y).0;
                image::Rgb([r, g, b])
            });
            // A single detection and recognition pass, without this outer repair step.
            match self.recognize_once(
                &proposal.patch,
                &std::sync::Arc::new(rgb),
                policy,
                cancellation,
            ) {
                Ok(document) => {
                    if let [reading] = document.lines.as_slice()
                        && confirmed_reading(reading, &expected, proposal.ink)
                    {
                        line.text.clone_from(&reading.text);
                        line.confidence_milli = line.confidence_milli.min(reading.confidence_milli);
                    }
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(_) => {}
            }
            if attempts == 2 {
                break;
            }
        }
        Ok(())
    }
}

fn expected_text(text: &str) -> Option<String> {
    let (number, words) = text.split_once(".* ")?;
    if number.len() != 1
        || !number.as_bytes()[0].is_ascii_digit()
        || !words.starts_with(char::is_alphabetic)
        || words.split_whitespace().nth(1).is_none()
    {
        return None;
    }
    Some(format!("{number} * {words}"))
}

struct Proposal {
    patch: RgbaImage,
    ink: PhysicalRect,
}

fn contrast(pixel: Rgba<u8>, paper: Rgba<u8>) -> u8 {
    pixel
        .0
        .into_iter()
        .zip(paper.0)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or(0)
}

fn run(columns: &[u32], from: usize) -> Option<std::ops::Range<usize>> {
    let left = from + columns.get(from..)?.iter().position(|&bits| bits != 0)?;
    let right = left
        + columns[left..]
            .iter()
            .take_while(|&&bits| bits != 0)
            .count();
    Some(left..right)
}

fn isolate(source: &RgbaImage, line: &OcrLine) -> Option<Proposal> {
    let PhysicalRect {
        x,
        y,
        width,
        height,
    } = line.bounds;
    let (x, y) = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
    let [tl, tr, br, bl] = line.quad?.points;
    // A long detector edge can drift two pixels over a horizontal native row.
    // Keep the native ink checks independent of this small detector tilt.
    let vertical_drift = (width / 64).clamp(1, 2);
    if !(12..=44).contains(&height)
        || !(2 * height..=768).contains(&width)
        || x.checked_add(width)? > source.width()
        || y.checked_add(height)? > source.height()
        || tr.x <= tl.x
        || bl.y <= tl.y
        || tl.y.abs_diff(tr.y) > vertical_drift
        || bl.y.abs_diff(br.y) > vertical_drift
        || tl.x.abs_diff(bl.x) > 1
        || tr.x.abs_diff(br.x) > 1
    {
        return None;
    }
    let paper = *source.get_pixel(x, y);
    let delta = |dx, dy| contrast(*source.get_pixel(x + dx, y + dy), paper);
    if paper.0[3] != 255 || (0..height).any(|dy| delta(0, dy) > 4) {
        return None;
    }
    // The quantity and star share a baseline band. Adjacent rows may intrude into
    // the detector rectangle, especially near the descenders of a longer word.
    let has_prefix = |dy| (0..height).any(|dx| delta(dx, dy) >= 16);
    let mid = height / 2;
    if !has_prefix(mid) {
        return None;
    }
    let top = (0..mid)
        .rev()
        .take_while(|&dy| has_prefix(dy))
        .last()
        .unwrap_or(mid);
    let bottom = (mid..height).find(|&dy| !has_prefix(dy)).unwrap_or(height);
    let glyph = bottom - top;
    if !(7..=28).contains(&glyph) || top == 0 || bottom == height {
        return None;
    }
    let mut columns = vec![0u32; (height * 2) as usize];
    for (dx, bits) in columns.iter_mut().enumerate() {
        for dy in top..bottom {
            if delta(dx as u32, dy) >= 8 {
                *bits |= 1 << (dy - top);
            }
        }
    }
    let digit = run(&columns, 0)?;
    let star = run(&columns, digit.end)?;
    let word = run(&columns, star.end)?;
    let star_rows = columns[star.clone()]
        .iter()
        .fold(0, |mask, bits| mask | bits);
    let star_top = star_rows.trailing_zeros();
    let star_bottom = u32::BITS - star_rows.leading_zeros();
    if digit.start == 0
        || digit.len() > glyph as usize
        || star.len() < 3
        || star.len() > glyph as usize
        || star_top > glyph / 3
        || star_bottom < star_top + 3
        || star_bottom > glyph * 3 / 4
        || !(2..=glyph as usize).contains(&(star.start - digit.end))
        || word.start - star.end < 2
    {
        return None;
    }
    // A weak or touching dot at the baseline must also veto a correction.
    let lower = ((1u32 << glyph) - 1) ^ ((1u32 << (glyph * 3 / 4)) - 1);
    let last_col = columns[digit.end - 1];
    if last_col & lower != 0 && last_col & (!lower & !3) == 0 {
        return None;
    }
    for dy in top..bottom {
        for dx in digit.end..star.end {
            if (dx < star.start || dy >= top + star_bottom) && delta(dx as u32, dy) > 4 {
                return None;
            }
        }
    }
    let descenders_end = (bottom + glyph.div_ceil(3)).min(height);
    let row_end = (bottom..descenders_end)
        .find(|&dy| has_prefix(dy))
        .unwrap_or(descenders_end);
    let (pad_x, pad_y) = (2 * glyph, glyph + 2);
    let mut patch = RgbaImage::from_pixel(width + pad_x * 2, row_end - top + pad_y * 2, paper);
    let (mut left, mut upper, mut right, mut lower) = (width, row_end, 0, 0);
    for dy in top..row_end {
        for dx in 0..width {
            let pixel = *source.get_pixel(x + dx, y + dy);
            if pixel.0[3] != 255 {
                return None;
            }
            patch.put_pixel(pad_x + dx, pad_y + dy - top, pixel);
            if contrast(pixel, paper) >= 8 {
                left = left.min(dx);
                upper = upper.min(dy);
                right = right.max(dx + 1);
                lower = lower.max(dy + 1);
            }
        }
    }
    let ink = PhysicalRect {
        x: (pad_x + left) as i32,
        y: (pad_y + upper - top) as i32,
        width: right - left,
        height: lower - upper,
    };
    Some(Proposal { patch, ink })
}

fn confirmed_reading(reading: &OcrLine, expected: &str, ink: PhysicalRect) -> bool {
    let bounds = reading.bounds;
    reading.text == expected
        && reading.confidence_milli >= 950
        && !reading.ocr_readings_disagree
        && bounds.x <= ink.x
        && bounds.y <= ink.y
        && i64::from(bounds.x) + i64::from(bounds.width) >= i64::from(ink.x) + i64::from(ink.width)
        && i64::from(bounds.y) + i64::from(bounds.height)
            >= i64::from(ink.y) + i64::from(ink.height)
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};
    use rust_protocol::{OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

    use super::*;

    fn line(text: &str, x: i32, y: i32, width: u32, height: u32) -> OcrLine {
        let right = x + width as i32;
        let bottom = y + height as i32;
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x,
                y,
                width,
                height,
            },
            quad: Some(PhysicalQuad {
                points: [(x, y), (right, y + 1), (right, bottom), (x, bottom - 1)]
                    .map(|(x, y)| PhysicalPoint { x, y }),
            }),
            confidence_milli: 970,
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn isolates_a_quantity_row_and_preserves_a_real_period_in_the_same_gap() {
        let ink = Rgba([30, 30, 30, 255]);
        let mut image = RgbaImage::from_pixel(100, 40, Rgba([250, 250, 250, 255]));
        for y in 14..26 {
            image.put_pixel(17, y, ink);
            for x in [40, 42, 51, 67] {
                image.put_pixel(x, y, ink);
            }
        }
        for (dy, row) in ["..#..", "#.#.#", ".###.", "#.#.#", "..#.."]
            .iter()
            .enumerate()
        {
            for (dx, value) in row.bytes().enumerate() {
                if value == b'#' {
                    image.put_pixel(25 + dx as u32, 14 + dy as u32, ink);
                }
            }
        }
        // The detector box also reaches text from the lines above and below.
        for x in 17..30 {
            for y in [10, 30] {
                image.put_pixel(x, y, ink);
            }
        }
        let reading = line("1.* Spare parts", 10, 8, 70, 24);
        let proposal = isolate(&image, &reading).unwrap();
        assert_eq!(proposal.patch.dimensions(), (118, 44));
        assert_eq!(
            proposal.ink,
            PhysicalRect {
                x: 31,
                y: 14,
                width: 51,
                height: 12
            }
        );

        // One low stroke in the otherwise blank gap disproves the repair.
        image.put_pixel(22, 24, ink);
        assert!(isolate(&image, &reading).is_none());
        image.put_pixel(22, 24, Rgba([245, 245, 245, 255]));
        assert!(isolate(&image, &reading).is_none());
    }

    #[test]
    fn isolates_native_quantity_row_with_two_pixels_of_detector_drift() {
        let paper = Rgba([255, 255, 255, 255]);
        let ink = Rgba([30, 30, 30, 255]);
        let mut image = RgbaImage::from_pixel(173, 25, paper);
        // The native digit and star, reduced to their contrast mask. The
        // adjacent rows still intersect the detector rectangle.
        for (dy, row) in [
            "...###.........##...",
            ".#####.......#.##.#.",
            "######......########",
            "##.###........####..",
            "...###......########",
            "...###.......######.",
            "...###.........##...",
            "...###..............",
            "...###..............",
            "...###..............",
            "...###..............",
            "...###..............",
        ]
        .iter()
        .enumerate()
        {
            for (dx, value) in row.bytes().enumerate() {
                if value == b'#' {
                    image.put_pixel(5 + dx as u32, 6 + dy as u32, ink);
                }
            }
        }
        for y in 6..18 {
            image.put_pixel(30, y, ink);
        }
        image.put_pixel(169, 21, ink);
        for y in [0, 1, 22, 23, 24] {
            image.put_pixel(8, y, ink);
        }

        let reading_with_drift = |drift| {
            let mut reading = line("1.* Type-C data cable", 0, 0, 173, 25);
            let points = &mut reading.quad.as_mut().unwrap().points;
            points[1].y = drift;
            points[3].y = 25 - drift;
            reading
        };
        let reading = reading_with_drift(2);
        let proposal = isolate(&image, &reading).unwrap();
        assert_eq!(proposal.patch.dimensions(), (221, 44));
        assert_eq!(
            proposal.ink,
            PhysicalRect {
                x: 29,
                y: 14,
                width: 165,
                height: 16,
            }
        );
        assert!(isolate(&image, &reading_with_drift(3)).is_none());
        for dot in [ink, Rgba([250, 250, 250, 255])] {
            image.put_pixel(13, 17, dot);
            assert!(isolate(&image, &reading).is_none());
        }
    }

    #[test]
    fn the_independent_read_must_cover_and_preserve_the_whole_row() {
        assert_eq!(
            expected_text("3.* Spare parts").as_deref(),
            Some("3 * Spare parts")
        );
        for literal in [
            "1.",
            "1.*",
            "*.exe",
            "v1.* Spare parts",
            "1.*.dll next file",
        ] {
            assert!(expected_text(literal).is_none(), "{literal}");
        }
        let ink = PhysicalRect {
            x: 21,
            y: 12,
            width: 79,
            height: 12,
        };
        let confirmed = line("3 * Spare parts", 17, 5, 90, 24);
        assert!(confirmed_reading(&confirmed, "3 * Spare parts", ink));
        for text in [
            "2 * Spare parts",
            "3.* Spare parts",
            "3 * Spare part",
            "3 *",
        ] {
            assert!(!confirmed_reading(&confirmed, text, ink));
        }
        let clipped = line("3 * Spare parts", 38, 5, 69, 24);
        assert!(!confirmed_reading(&clipped, "3 * Spare parts", ink));
        let mut weak = confirmed.clone();
        weak.confidence_milli = 949;
        assert!(!confirmed_reading(&weak, "3 * Spare parts", ink));
        let mut disputed = confirmed;
        disputed.ocr_readings_disagree = true;
        assert!(!confirmed_reading(&disputed, "3 * Spare parts", ink));
    }
}
