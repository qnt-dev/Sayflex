use std::borrow::Cow;

use image::{RgbImage, imageops};
use rust_protocol::{OcrLine, PhysicalQuad, PhysicalRect};

use super::{
    CancellationToken, CroppedLine, DETECTION_SIDE_LIMIT, ModelFamily, OcrError, PpOcrAdapter,
    best_reading_per_line, bounds_for, quad_for,
};

const MAX_WINDOWS: usize = 4;
const MAX_INSPECTED: usize = 24;

pub(super) enum Languages<'a> {
    Preferred(&'a [ModelFamily]),
    Auto(ModelFamily),
}

impl Languages<'_> {
    fn candidates(&self, family: ModelFamily, text: &str) -> Option<Cow<'_, [ModelFamily]>> {
        match self {
            Self::Preferred(configured) if configured.contains(&family) => {
                Some(Cow::Borrowed(*configured))
            }
            Self::Auto(page_family) if *page_family == family => {
                // The page winner can read ASCII using a different script's
                // model. A native crop can settle its casing and punctuation.
                // Never widen the competition for the page or a mixed line.
                let ascii_prose = text.is_ascii()
                    && text
                        .split_whitespace()
                        .filter(|word| word.bytes().any(|c| c.is_ascii_alphabetic()))
                        .nth(2)
                        .is_some();
                if *page_family != ModelFamily::English && ascii_prose {
                    Some(Cow::Owned(vec![*page_family, ModelFamily::English]))
                } else {
                    Some(Cow::Borrowed(std::slice::from_ref(page_family)))
                }
            }
            _ => None,
        }
    }
}

struct SearchRegion {
    window: PhysicalRect,
    owned: PhysicalRect,
    ink: Ink,
}

struct RefinedLine {
    crop: CroppedLine,
    family: ModelFamily,
    line: OcrLine,
}

impl PpOcrAdapter {
    pub(super) fn refine_small_lines(
        &self,
        image: &RgbImage,
        crops: &mut [CroppedLine],
        languages: Languages<'_>,
        lines: &mut [Option<(ModelFamily, OcrLine)>],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let (width, height) = image.dimensions();
        if width.max(height) <= DETECTION_SIDE_LIMIT {
            return Ok(());
        }
        // Include unread detections in the ownership check. A nearby caption
        // still owns its pixels even if neither preferred family could read it.
        let boxes: Vec<_> = crops
            .iter()
            .map(|crop| bounds_for(&crop.bounds, width, height))
            .collect();
        let mut inspected = 0;
        let mut attempts = 0;
        for (index, slot) in lines.iter_mut().enumerate() {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            if attempts == MAX_WINDOWS || inspected == MAX_INSPECTED {
                break;
            }
            let Some((family, source)) = slot.as_ref() else {
                continue;
            };
            if source.ocr_readings_disagree
                || !upright(source.quad)
                || source.text.split_whitespace().nth(2).is_none()
            {
                continue;
            }
            let Some(window) = search_window(source.bounds, width, height) else {
                continue;
            };
            inspected += 1;
            let Some(owned) = owned_region(window, index, &boxes) else {
                continue;
            };
            let surface = imageops::crop_imm(
                image,
                owned.x as u32,
                owned.y as u32,
                owned.width,
                owned.height,
            );
            let Some(ink) = small_ink(&surface.to_image(), owned, source.bounds) else {
                continue;
            };
            let Some(families) = languages.candidates(*family, &source.text) else {
                continue;
            };
            let sample = imageops::crop_imm(
                image,
                window.x as u32,
                window.y as u32,
                window.width,
                window.height,
            )
            .to_image();
            attempts += 1;
            // A failed optional inference cannot take a verified page reading away.
            let region = SearchRegion { window, owned, ink };
            let refined = self.read_small_window(&sample, region, source, &families, cancellation);
            match refined {
                Ok(Some(refined)) => {
                    crops[index] = refined.crop;
                    *slot = Some((refined.family, refined.line));
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Ok(None) | Err(_) => {}
            }
        }
        Ok(())
    }

    fn read_small_window(
        &self,
        sample: &RgbImage,
        region: SearchRegion,
        source: &OcrLine,
        families: &[ModelFamily],
        cancellation: &CancellationToken,
    ) -> Result<Option<RefinedLine>, OcrError> {
        let SearchRegion { window, owned, ink } = region;
        let local = self.detect_lines(sample, cancellation)?;
        let right = window.x as u32 + window.width;
        let bottom = window.y as u32 + window.height;
        let mut matched = None;
        for mut crop in local {
            for point in &mut crop.bounds.points {
                point.x += window.x as f32;
                point.y += window.y as f32;
            }
            let bounds = bounds_for(&crop.bounds, right, bottom);
            if !intersects(bounds, ink.bounds) {
                continue;
            }
            let quad = quad_for(&crop.bounds, right, bottom);
            if matched.is_some()
                || !upright(quad)
                || !contains(owned, bounds)
                || !tighter_ownership(source.bounds, bounds, ink.bounds)
                || !quad.is_some_and(|q| covers_ink(q, ink.bounds))
            {
                return Ok(None);
            }
            matched = Some(crop);
        }
        let Some(crop) = matched else { return Ok(None) };
        let mut readings = Vec::with_capacity(families.len());
        for &family in families {
            let result = self.recognize_family(
                family,
                std::slice::from_ref(&crop),
                right,
                bottom,
                cancellation,
            )?;
            readings.push((family, result));
        }
        let (best, _) = best_reading_per_line(&readings, 1);
        let Some((family, line)) = best.into_iter().flatten().next() else {
            return Ok(None);
        };
        if line.confidence_milli < 950
            || line.confidence_milli.saturating_add(10) < source.confidence_milli
            || !supported_edit(&source.text, &line.text, ink.dot_at_right)
        {
            return Ok(None);
        }
        Ok(Some(RefinedLine { crop, family, line }))
    }
}

fn upright(quad: Option<PhysicalQuad>) -> bool {
    quad.is_some_and(|quad| {
        let [tl, tr, br, bl] = quad.points;
        tl.x < tr.x && bl.x < br.x && tl.y.abs_diff(tr.y) <= 2 && bl.y.abs_diff(br.y) <= 2
    })
}

fn search_window(b: PhysicalRect, width: u32, height: u32) -> Option<PhysicalRect> {
    if !(10..=24).contains(&b.height)
        || !(40..=360).contains(&b.width)
        || b.width < 4 * b.height
        || b.x < 24
        || b.y < 16
    {
        return None;
    }
    let x = b.x - 24;
    let y = b.y - 16;
    let w = b.width + 48;
    let h = b.height + 32;
    (x as u32 + w <= width && y as u32 + h <= height).then_some(PhysicalRect {
        x,
        y,
        width: w,
        height: h,
    })
}

fn right(b: PhysicalRect) -> i64 {
    i64::from(b.x) + i64::from(b.width)
}
fn bottom(b: PhysicalRect) -> i64 {
    i64::from(b.y) + i64::from(b.height)
}

fn intersects(a: PhysicalRect, b: PhysicalRect) -> bool {
    right(a) > i64::from(b.x)
        && right(b) > i64::from(a.x)
        && bottom(a) > i64::from(b.y)
        && bottom(b) > i64::from(a.y)
}

fn contains(a: PhysicalRect, b: PhysicalRect) -> bool {
    a.x <= b.x && a.y <= b.y && right(a) >= right(b) && bottom(a) >= bottom(b)
}

// A search window can include parts of other lines. Only the pixels on our
// side of the gap may justify replacing this particular source detection.
fn owned_region(
    window: PhysicalRect,
    index: usize,
    boxes: &[PhysicalRect],
) -> Option<PhysicalRect> {
    let source = boxes[index];
    let (mut x, mut y, mut r, mut b) = (
        i64::from(window.x),
        i64::from(window.y),
        right(window),
        bottom(window),
    );
    for (other, &rect) in boxes.iter().enumerate() {
        if other == index || !intersects(rect, window) {
            continue;
        }
        if right(rect) <= i64::from(source.x) {
            x = x.max((right(rect) + i64::from(source.x)) / 2);
        } else if right(source) <= i64::from(rect.x) {
            r = r.min((right(source) + i64::from(rect.x)) / 2);
        } else if bottom(rect) <= i64::from(source.y) {
            y = y.max((bottom(rect) + i64::from(source.y)) / 2);
        } else if bottom(source) <= i64::from(rect.y) {
            b = b.min((bottom(source) + i64::from(rect.y)) / 2);
        } else {
            return None;
        }
    }
    Some(PhysicalRect {
        x: x as i32,
        y: y as i32,
        width: (r - x) as u32,
        height: (b - y) as u32,
    })
}

fn covers_ink(quad: PhysicalQuad, ink: PhysicalRect) -> bool {
    let [tl, tr, br, bl] = quad.points;
    tl.x.max(bl.x) <= ink.x
        && i64::from(tr.x.min(br.x)) >= right(ink)
        && tl.y.max(tr.y) <= ink.y
        && i64::from(bl.y.min(br.y)) >= bottom(ink)
}

#[derive(Clone, Copy)]
struct Ink {
    bounds: PhysicalRect,
    dot_at_right: bool,
}

// Only nominate nearly flat backgrounds. Measure the whole window so an
// omitted end stop can extend just outside the original detector rectangle.
fn small_ink(image: &RgbImage, window: PhysicalRect, original: PhysicalRect) -> Option<Ink> {
    let (w, h) = image.dimensions();
    let paper = image.get_pixel(0, 0).0;
    let contrast = |x, y| {
        image
            .get_pixel(x, y)
            .0
            .into_iter()
            .zip(paper)
            .map(|(a, b)| a.abs_diff(b))
            .max()
            .unwrap_or(0)
    };
    if (0..w).any(|x| contrast(x, 0) > 12 || contrast(x, h - 1) > 12)
        || (0..h).any(|y| contrast(0, y) > 12 || contrast(w - 1, y) > 12)
    {
        return None;
    }
    let (mut l, mut t, mut r, mut b) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if contrast(x, y) >= 30 {
                l = l.min(x);
                t = t.min(y);
                r = r.max(x + 1);
                b = b.max(y + 1);
            }
        }
    }
    if b <= t || !(5..=10).contains(&(b - t)) || original.height * 3 < (b - t) * 5 {
        return None;
    }
    let bounds = PhysicalRect {
        x: window.x + l as i32,
        y: window.y + t as i32,
        width: r - l,
        height: b - t,
    };
    if original.x.abs_diff(bounds.x) > 7
        || right(original).abs_diff(right(bounds)) > 7
        || bounds.y < original.y - 1
        || bottom(bounds) > bottom(original) + 1
    {
        return None;
    }
    // A newly read final period must also have a short low stroke at the
    // rightmost edge of the source ink. Antialiasing can join it to a letter.
    let mut edge = (t..b).filter(|&y| contrast(r - 1, y) >= 30);
    let first = edge.next()?;
    let dot_at_right = first >= t + (b - t) / 2 && edge.next_back().unwrap_or(first) - first <= 1;
    Some(Ink {
        bounds,
        dot_at_right,
    })
}

fn tighter_ownership(old: PhysicalRect, new: PhysicalRect, ink: PhysicalRect) -> bool {
    new.height + 3 <= old.height
        && new.x.abs_diff(old.x) <= 6
        && right(new).abs_diff(right(old)) <= 6
        && new.y >= old.y - 1
        && bottom(new) <= bottom(old) + 1
        && new.x <= ink.x
        && right(new) >= right(ink)
        && new.y <= ink.y
        && bottom(new) >= bottom(ink)
}

fn supported_edit(original: &str, candidate: &str, dot_at_right: bool) -> bool {
    if original == candidate || original.split_whitespace().take(3).count() < 3 {
        return false;
    }
    let body = if !original.ends_with('.') && candidate.ends_with('.') {
        if !dot_at_right
            || !original
                .split_whitespace()
                .next_back()
                .is_some_and(|word| word.chars().all(char::is_alphabetic))
        {
            return false;
        }
        &candidate[..candidate.len() - 1]
    } else {
        candidate
    };
    if !original.eq_ignore_ascii_case(body) {
        return false;
    }
    let mut differences = 0;
    for (old, new) in original.split_whitespace().zip(body.split_whitespace()) {
        if old == new {
            continue;
        }
        if old.len() < 4
            || !old.bytes().all(|ch| ch.is_ascii_alphabetic())
            || old.bytes().all(|ch| ch.is_ascii_uppercase())
        {
            return false;
        }
        differences += old.bytes().zip(new.bytes()).filter(|(a, b)| a != b).count();
    }
    differences <= 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use rust_protocol::PhysicalPoint;

    #[test]
    fn auto_can_recheck_plain_ascii_prose_without_switching_mixed_or_configured_scripts() {
        use ModelFamily::{Arabic, ChineseGeneral, EasternSlavic, English};
        let text = "Read the complete note";
        let auto = Languages::Auto(EasternSlavic);
        assert_eq!(
            &*auto.candidates(EasternSlavic, text).unwrap(),
            &[EasternSlavic, English]
        );
        assert_eq!(
            &*Languages::Auto(English).candidates(English, text).unwrap(),
            &[English]
        );
        for (family, sample) in [
            (EasternSlavic, "Read полный report"),
            (ChineseGeneral, "查看 source text"),
            (Arabic, "Read هذا النص"),
            (EasternSlavic, "BUILD 42 900"),
        ] {
            assert_eq!(
                &*Languages::Auto(family).candidates(family, sample).unwrap(),
                &[family]
            );
        }
        assert!(auto.candidates(Arabic, text).is_none());
        let configured = [EasternSlavic];
        assert_eq!(
            &*Languages::Preferred(&configured)
                .candidates(EasternSlavic, text)
                .unwrap(),
            &configured
        );
        assert!(
            Languages::Preferred(&configured)
                .candidates(English, text)
                .is_none()
        );
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> PhysicalRect {
        PhysicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn quad(b: PhysicalRect) -> PhysicalQuad {
        let r = right(b) as i32;
        let d = bottom(b) as i32;
        PhysicalQuad {
            points: [
                PhysicalPoint { x: b.x, y: b.y },
                PhysicalPoint { x: r, y: b.y },
                PhysicalPoint { x: r, y: d },
                PhysicalPoint { x: b.x, y: d },
            ],
        }
    }

    #[test]
    fn nearby_duplicate_rows_keep_distinct_pixels_and_geometry() {
        let top = rect(2112, 939, 124, 18);
        let lower = rect(2112, 965, 124, 18);
        let boxes = [top, lower];
        let mut owned = Vec::new();
        for (index, original) in boxes.iter().copied().enumerate() {
            let window = search_window(original, 3840, 2160).unwrap();
            assert!(intersects(window, boxes[1 - index]));
            let area = owned_region(window, index, &boxes).unwrap();
            assert!(contains(area, original));
            assert!(!intersects(area, boxes[1 - index]));
            owned.push(area);
        }
        assert_eq!(bottom(owned[0]), i64::from(owned[1].y));
        assert!(!intersects(owned[0], owned[1]));
        let overlap = rect(2170, 950, 124, 18);
        assert!(
            owned_region(search_window(top, 3840, 2160).unwrap(), 0, &[top, overlap]).is_none()
        );
        assert!(search_window(rect(5, 20, 124, 18), 3840, 2160).is_none());
    }

    #[test]
    fn only_a_tighter_quad_containing_the_tiny_source_ink_can_replace_the_line() {
        let original = rect(2112, 939, 124, 18);
        let ink = rect(2115, 945, 120, 9);
        let local = rect(2113, 943, 124, 11);
        assert!(tighter_ownership(original, local, ink));
        assert!(covers_ink(quad(local), ink));
        assert!(!tighter_ownership(original, original, ink));
        assert!(!tighter_ownership(original, rect(2113, 943, 120, 11), ink));
        assert!(!tighter_ownership(original, rect(2113, 969, 124, 11), ink));
        let mut clipped = quad(local);
        clipped.points[2].x = 2233;
        assert!(!covers_ink(clipped, ink));
        let mut inverted = quad(original);
        inverted.points.rotate_left(2);
        assert!(!upright(Some(inverted)));
    }

    #[test]
    fn original_pixels_must_show_small_ink_on_flat_paper_and_a_low_terminal_stroke() {
        let window = rect(100, 100, 176, 50);
        let original = rect(124, 116, 124, 18);
        for (paper, pen) in [(240, 50), (20, 80)] {
            let mut pixels = RgbImage::from_pixel(176, 50, Rgb([paper; 3]));
            for x in (26..146).step_by(3) {
                for y in 21..30 {
                    pixels.put_pixel(x, y, Rgb([pen; 3]));
                }
            }
            pixels.put_pixel(147, 28, Rgb([pen; 3]));
            let ink = small_ink(&pixels, window, original).unwrap();
            assert_eq!(ink.bounds, rect(126, 121, 122, 9));
            assert!(ink.dot_at_right);
            pixels.put_pixel(147, 21, Rgb([pen; 3]));
            assert!(!small_ink(&pixels, window, original).unwrap().dot_at_right);
            pixels.put_pixel(18, 31, Rgb([pen; 3]));
            assert!(small_ink(&pixels, window, original).is_none());
            pixels.put_pixel(18, 31, Rgb([paper; 3]));
            pixels.put_pixel(0, 10, Rgb([pen; 3]));
            assert!(small_ink(&pixels, window, original).is_none());
        }
    }

    #[test]
    fn corroborated_case_and_period_cannot_change_words_numbers_or_internal_symbols() {
        assert!(supported_edit(
            "Check Unibrand now",
            "Check UniBrand now.",
            true
        ));
        assert!(!supported_edit(
            "Check Unibrand now",
            "Check UniBrand now.",
            false
        ));
        assert!(supported_edit(
            "Read Keyname here.",
            "Read KeyName here.",
            false
        ));
        for (source, candidate) in [
            ("Have 24 tokens", "Have 42 tokens"),
            ("Read OPEN here", "Read Open here"),
            ("Find /a/File here", "Find /a/file here"),
            ("Run file.exe now", "Run File.exe now"),
            ("Open technical value", "Open technician value"),
            ("Keep all words.", "Keep all words"),
            ("Read 24.5 now", "Read 245 now"),
            ("Browse item 42", "Browse item 42."),
            ("One odd word", "One odd word"),
            ("Keyname", "KeyName"),
        ] {
            assert!(
                !supported_edit(source, candidate, true),
                "{source} -> {candidate}"
            );
        }
    }
}
