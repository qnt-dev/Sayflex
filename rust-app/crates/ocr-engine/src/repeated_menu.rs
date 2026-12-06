use std::ops::Range;

use image::RgbaImage;
use rust_protocol::{OcrLine, PhysicalRect};

// Use the OCR engine's 930-milli threshold for confirmed textual readings.
const CONFIRMED_ELLIPSIS_MIN_CONFIDENCE: u16 = 930;

struct Dots {
    x: Range<u32>,
    y: Range<u32>,
    frame_x: u32,
    paper: [u8; 4],
}

/// Only nominate a repeated control when the recognizer itself disagrees:
/// one copy of identical ink was called a period, the other an ellipsis.
pub(super) fn omit_confirmed_controls(image: &RgbaImage, lines: &mut Vec<OcrLine>) {
    let candidates: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let period = match line.text.trim() {
                "." => true,
                "…" | "..." => false,
                _ => return None,
            };
            let mark = three_dots_at_frame(image, line.bounds)?;
            lines
                .iter()
                .any(|other| has_centered_heading(image, &mark, other))
                .then_some((index, period, mark))
        })
        .collect();
    if candidates.len() < 2 {
        return;
    }
    let confirmed_ellipses: Vec<_> = candidates
        .iter()
        .filter_map(|(index, period, mark)| {
            let line = &lines[*index];
            (!*period
                && line.confidence_milli >= CONFIRMED_ELLIPSIS_MIN_CONFIDENCE
                && !line.ocr_readings_disagree)
                .then_some(mark)
        })
        .collect();
    // Protect every matching copy. A second pair of weaker readings must
    // not override an agreed ellipsis with the same ink.
    let suppressible: Vec<_> = candidates
        .iter()
        .filter(|(_, _, mark)| {
            !confirmed_ellipses
                .iter()
                .any(|confirmed| same_control_ink(image, mark, confirmed))
        })
        .collect();
    let mut omit = vec![false; lines.len()];
    for (i, (index, period, mark)) in suppressible.iter().copied().enumerate() {
        for (other_index, other_period, other) in suppressible[i + 1..].iter().copied() {
            if period != other_period && same_control(image, mark, other) {
                omit[*index] = true;
                omit[*other_index] = true;
            }
        }
    }
    let mut flags = omit.into_iter();
    lines.retain(|_| !flags.next().unwrap());
}

fn difference(a: [u8; 4], b: [u8; 4]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn within_image(image: &RgbaImage, bounds: PhysicalRect) -> Option<(Range<u32>, Range<u32>)> {
    let x = u32::try_from(bounds.x).ok()?;
    let y = u32::try_from(bounds.y).ok()?;
    let r = x.checked_add(bounds.width)?;
    let b = y.checked_add(bounds.height)?;
    (x < r && r <= image.width() && y < b && b <= image.height()).then_some((x..r, y..b))
}

fn three_dots_at_frame(image: &RgbaImage, bounds: PhysicalRect) -> Option<Dots> {
    let (xs, ys) = within_image(image, bounds)?;
    if bounds.width > 80 || bounds.height > 48 {
        return None;
    }
    let paper = image.get_pixel(xs.start, ys.start).0;
    if paper[3] != 255 {
        return None;
    }
    let mut shapes: Vec<(Range<u32>, Range<u32>)> = Vec::new();
    for x in xs {
        let mut rows = ys
            .clone()
            .filter(|&y| difference(image.get_pixel(x, y).0, paper) >= 45);
        if let Some(top) = rows.next() {
            let bottom = rows.next_back().unwrap_or(top) + 1;
            if let Some((rx, ry)) = shapes.last_mut().filter(|(rx, _)| rx.end == x) {
                rx.end = x + 1;
                ry.start = ry.start.min(top);
                ry.end = ry.end.max(bottom);
            } else {
                shapes.push((x..x + 1, top..bottom));
            }
        }
    }
    let [(a, row), (b, middle), (c, last)] = shapes.as_slice() else {
        return None;
    };
    let w = a.end - a.start;
    let h = row.end - row.start;
    let pitch = b.start - a.start;
    if !(2..=10).contains(&w)
        || w.abs_diff(h) > 1
        || h < 2
        || b.end - b.start != w
        || c.end - c.start != w
        || row != middle
        || row != last
        || c.start - b.start != pitch
        || !(w + 1..=3 * w).contains(&pitch)
    {
        return None;
    }
    let mut filled = 0;
    for dx in 0..w {
        for y in row.clone() {
            let ink = |x| difference(image.get_pixel(x + dx, y).0, paper) >= 45;
            let first = ink(a.start);
            if ink(b.start) != first || ink(c.start) != first {
                return None;
            }
            filled += u32::from(first);
        }
    }
    if filled * 3 < 2 * w * h {
        return None;
    }

    // A narrow vertical card border separates the interior from a different
    // flat exterior. Keep dots on unframed backgrounds or inside prose.
    let width = c.end - a.start;
    let band = row.start.checked_sub(width)?..row.end.checked_add(width)?;
    if band.end > image.height() {
        return None;
    }
    let gutter = a.start.checked_sub(4 * width)?..a.start.saturating_sub(1);
    if gutter.into_iter().any(|x| {
        band.clone()
            .any(|y| difference(image.get_pixel(x, y).0, paper) >= 45)
    }) {
        return None;
    }
    let right = c
        .end
        .saturating_add(4 * width)
        .min(image.width().saturating_sub(1));
    let frame_x =
        (c.end + w..right).find(|&x| difference(image.get_pixel(x, row.start).0, paper) >= 12)?;
    let outer_x = (frame_x + 1..=(frame_x + w).min(image.width() - 1))
        .find(|&x| difference(image.get_pixel(x, row.start).0, paper) < 12)?;
    let edge = image.get_pixel(frame_x, row.start).0;
    let outer = image.get_pixel(outer_x, row.start).0;
    if outer == paper
        || !band.into_iter().all(|y| {
            image.get_pixel(frame_x, y).0 == edge
                && image.get_pixel(outer_x, y).0 == outer
                && image.get_pixel(frame_x - 1, y).0 == paper
        })
    {
        return None;
    }
    Some(Dots {
        x: a.start..c.end,
        y: row.clone(),
        frame_x,
        paper,
    })
}

fn has_centered_heading(image: &RgbaImage, mark: &Dots, line: &OcrLine) -> bool {
    let Some((xs, ys)) = within_image(image, line.bounds) else {
        return false;
    };
    let width = mark.x.end - mark.x.start;
    if !ys.contains(&mark.y.start)
        || line.bounds.height > 5 * width
        || line.bounds.width > 24 * width
        || mark.x.start.saturating_sub(xs.end) < 8 * width
        || line
            .text
            .split_whitespace()
            .filter(|word| word.chars().any(char::is_alphabetic))
            .count()
            < 2
    {
        return false;
    }
    let mut ink = ys.filter(|&y| {
        xs.clone()
            .any(|x| difference(image.get_pixel(x, y).0, mark.paper) >= 45)
    });
    let Some(top) = ink.next() else {
        return false;
    };
    let bottom = ink.next_back().unwrap_or(top);
    let height = bottom - top + 1;
    height >= 3 * (mark.y.end - mark.y.start)
        && (top + bottom).abs_diff(mark.y.start + mark.y.end - 1) <= height / 3
}

fn same_control(image: &RgbaImage, a: &Dots, b: &Dots) -> bool {
    a.y.start.abs_diff(b.y.start) >= 4 * (a.x.end - a.x.start) && same_control_ink(image, a, b)
}

fn same_control_ink(image: &RgbaImage, a: &Dots, b: &Dots) -> bool {
    a.x == b.x
        && a.frame_x == b.frame_x
        && a.paper == b.paper
        && a.y.len() == b.y.len()
        && a.y.clone().zip(b.y.clone()).all(|(ay, by)| {
            a.x.clone()
                .all(|x| image.get_pixel(x, ay) == image.get_pixel(x, by))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn line(text: &str, x: i32, y: i32, width: u32, height: u32) -> OcrLine {
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x,
                y,
                width,
                height,
            },
            quad: None,
            confidence_milli: 850,
            ocr_readings_disagree: false,
        }
    }

    fn card(baseline_dots: bool) -> (RgbaImage, Vec<OcrLine>) {
        let paper = Rgba([249, 248, 246, 255]);
        let ink = Rgba([61, 67, 69, 255]);
        let mut image = RgbaImage::from_pixel(200, 120, paper);
        for y in 0..image.height() {
            image.put_pixel(180, y, Rgba([219, 216, 213, 255]));
            for x in 181..image.width() {
                image.put_pixel(x, y, Rgba([255; 4]));
            }
        }
        let mut lines = Vec::new();
        for (y, title, mark) in [(25u32, "First title", "…"), (85, "Other title", ".")] {
            for x in [12..28, 32..47] {
                for x in x {
                    for y in y - 5..y + 6 {
                        image.put_pixel(x, y, ink);
                    }
                }
            }
            lines.push(line(title, 10, y as i32 - 8, 39, 17));
            let dot_y = if baseline_dots { y + 4 } else { y };
            for dx in [152, 156, 160] {
                for x in dx..dx + 2 {
                    for y in dot_y..dot_y + 2 {
                        image.put_pixel(x, y, ink);
                    }
                }
            }
            lines.push(line(mark, 150, dot_y as i32 - 3, 14, 8));
        }
        (image, lines)
    }

    #[test]
    fn removes_only_the_two_disagreeing_copies_of_a_centered_framed_control() {
        let (image, mut lines) = card(false);
        for (i, word) in ["O", "1", "2", "Wait…", "."].into_iter().enumerate() {
            lines.push(line(word, 12 + 12 * i as i32, 53, 10, 10));
        }
        omit_confirmed_controls(&image, &mut lines);
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            ["First title", "Other title", "O", "1", "2", "Wait…", "."]
        );
    }

    #[test]
    fn keeps_an_agreed_high_confidence_ellipsis_and_its_paired_period_in_either_order() {
        for (ellipsis, period) in [(1, 3), (3, 1)] {
            for notation in ["…", "..."] {
                let (image, mut lines) = card(false);
                lines[ellipsis].text = notation.into();
                lines[ellipsis].confidence_milli = CONFIRMED_ELLIPSIS_MIN_CONFIDENCE;
                lines[period].text = ".".into();
                let original = lines.clone();
                omit_confirmed_controls(&image, &mut lines);
                assert_eq!(lines, original);

                lines[ellipsis].ocr_readings_disagree = true;
                omit_confirmed_controls(&image, &mut lines);
                let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
                assert_eq!(texts, ["First title", "Other title"]);
            }
        }
    }

    #[test]
    fn the_confirmed_ellipsis_protects_all_copies_of_the_same_ink() {
        let (pair, mut lines) = card(false);
        let mut image = RgbaImage::new(200, 180);
        image::imageops::replace(&mut image, &pair, 0, 0);
        let third = image::imageops::crop_imm(&pair, 0, 0, 200, 60).to_image();
        image::imageops::replace(&mut image, &third, 0, 120);
        let mut third_lines = lines[..2].to_vec();
        for line in &mut third_lines {
            line.bounds.y += 120;
        }
        lines.extend(third_lines);
        lines[1].confidence_milli = 998;
        let original = lines.clone();
        omit_confirmed_controls(&image, &mut lines);
        assert_eq!(lines, original);
    }

    #[test]
    fn preserves_typographic_ellipses_single_controls_and_unframed_dots() {
        let (image, mut lines) = card(true);
        let original = lines.clone();
        omit_confirmed_controls(&image, &mut lines);
        assert_eq!(lines, original); // Dots on each heading's baseline.

        let (mut image, lines) = card(false);
        let mut consistent = lines.clone();
        consistent[3].text = "…".into();
        let expected = consistent.clone();
        omit_confirmed_controls(&image, &mut consistent);
        assert_eq!(consistent, expected);

        let mut single = lines[..2].to_vec();
        omit_confirmed_controls(&image, &mut single);
        assert_eq!(single, lines[..2]);

        let paper = *image.get_pixel(0, 0);
        for y in 0..image.height() {
            for x in 180..image.width() {
                image.put_pixel(x, y, paper);
            }
        }
        let mut unframed = lines.clone();
        omit_confirmed_controls(&image, &mut unframed);
        assert_eq!(unframed, lines);
    }
}
