use std::sync::Arc;

use image::{RgbImage, RgbaImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalRect};

use super::{
    CancellationToken, DETECTION_SIDE_LIMIT, ModelFamily, OcrDocument, OcrError, PpOcrAdapter,
    bounds_for, quad_for, uses_family_script,
};

const TILE_MARGIN: u32 = 128;
const TILE_CORE_SIDE: u32 = DETECTION_SIDE_LIMIT - 2 * TILE_MARGIN;
const INNER_EDGE_GUARD: u32 = 4;
// Covers a 5120x2880 selection with overlap. A larger selection can still
// recover the windows that fit, while retaining every full-frame reading.
const MAX_TILES: usize = 12;
const MAX_TILE_PIXELS: u64 = 20 * 1024 * 1024;
const MAX_LINE_CROPS: usize = 96;
const MAX_LINE_PIXELS: u64 = 3 * 1024 * 1024;
const MIN_RECOVERED_CONFIDENCE: u16 = 950;
const MIN_CLIPPED_FRAGMENT_ALPHANUMERICS: usize = 12;
const MAX_WEAK_LATIN_CONFIDENCE: u16 = 820;
const MIN_NATIVE_CYRILLIC_CONFIDENCE: u16 = 980;
const MIN_CYRILLIC_CONFIDENCE_GAIN: u16 = 180;
const MAX_SEAM_FRAGMENTS: usize = 96;
const MAX_SEAM_WINDOWS: usize = 4;
const MAX_SEAM_WINDOW_PIXELS: u64 = 512 * 1024;

#[derive(Clone, Copy)]
struct Tile {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Tile {
    fn right(self) -> u32 {
        self.x + self.width
    }

    fn bottom(self) -> u32 {
        self.y + self.height
    }

    fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

fn native_tiles((width, height): (u32, u32)) -> impl Iterator<Item = Tile> {
    let (columns, rows) = (
        width.div_ceil(TILE_CORE_SIDE),
        height.div_ceil(TILE_CORE_SIDE),
    );
    let partition = |index, count, size| {
        let edge = |i| (u64::from(i) * u64::from(size) / u64::from(count)) as u32;
        (
            edge(index).saturating_sub(TILE_MARGIN),
            edge(index + 1).saturating_add(TILE_MARGIN).min(size),
        )
    };
    (0..rows).flat_map(move |row| {
        let (y, bottom) = partition(row, rows, height);
        (0..columns).map(move |column| {
            let (x, right) = partition(column, columns, width);
            Tile {
                x,
                y,
                width: right - x,
                height: bottom - y,
            }
        })
    })
}

fn project_bounds(
    tile: Tile,
    local: PhysicalRect,
    (width, height): (u32, u32),
) -> Option<(PhysicalRect, [bool; 4])> {
    let (x, y) = (u32::try_from(local.x).ok()?, u32::try_from(local.y).ok()?);
    let (right, bottom) = (x.checked_add(local.width)?, y.checked_add(local.height)?);
    if local.width == 0 || local.height == 0 || right > tile.width || bottom > tile.height {
        return None;
    }
    Some((
        PhysicalRect {
            x: i32::try_from(tile.x + x).ok()?,
            y: i32::try_from(tile.y + y).ok()?,
            ..local
        },
        [
            tile.x != 0 && x < INNER_EDGE_GUARD,
            tile.right() < width && right > tile.width.saturating_sub(INNER_EDGE_GUARD),
            tile.y != 0 && y < INNER_EDGE_GUARD,
            tile.bottom() < height && bottom > tile.height.saturating_sub(INNER_EDGE_GUARD),
        ],
    ))
}

fn candidate_rect(tile: Tile, local: PhysicalRect, size: (u32, u32)) -> Option<PhysicalRect> {
    let (rect, edges) = project_bounds(tile, local, size)?;
    (edges == [false; 4]).then_some(rect)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Axis {
    X,
    Y,
}

type Span = (i64, i64);

impl Axis {
    fn spans(self, rect: PhysicalRect) -> (Span, Span) {
        let span = |start, width| (i64::from(start), i64::from(start) + i64::from(width));
        let x = span(rect.x, rect.width);
        let y = span(rect.y, rect.height);
        match self {
            Self::X => (x, y),
            Self::Y => (y, x),
        }
    }

    fn shared_inner_edges(self, first: Tile, second: Tile) -> Option<Span> {
        let (start, end) = match self {
            Self::X if first.y == second.y && first.height == second.height => {
                (second.x, first.right())
            }
            Self::Y if first.x == second.x && first.width == second.width => {
                (second.y, first.bottom())
            }
            _ => return None,
        };
        (end.checked_sub(start)? == 2 * TILE_MARGIN).then_some((i64::from(start), i64::from(end)))
    }
}

#[derive(Clone, Copy)]
struct SeamFragment {
    tile: Tile,
    bounds: PhysicalRect,
    axis: Axis,
    trailing: bool,
}

fn seam_fragment(tile: Tile, local: PhysicalRect, size: (u32, u32)) -> Option<SeamFragment> {
    let (bounds, edges) = project_bounds(tile, local, size)?;
    let (axis, trailing) = match edges {
        [true, false, false, false] => (Axis::X, false),
        [false, true, false, false] => (Axis::X, true),
        [false, false, true, false] => (Axis::Y, false),
        [false, false, false, true] => (Axis::Y, true),
        _ => return None,
    };
    Some(SeamFragment {
        tile,
        bounds,
        axis,
        trailing,
    })
}

fn aligned_cross_spans(a: Span, b: Span) -> bool {
    let overlap = a.1.min(b.1) - a.0.max(b.0);
    overlap * 2 >= (a.1 - a.0).max(b.1 - b.0)
}

#[derive(Clone, Copy)]
struct SeamRetry {
    tile: Tile,
    bounds: PhysicalRect,
    axis: Axis,
    shared_span: Span,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadingTarget {
    Append,
    Replace(usize),
    ReplaceClipped(usize),
    RereadCyrillic(usize),
}

impl ReadingTarget {
    fn store(self, lines: &mut Vec<OcrLine>, line: OcrLine) {
        if line.confidence_milli < MIN_RECOVERED_CONFIDENCE
            || line.ocr_readings_disagree
            || line.text.trim().is_empty()
        {
            return;
        }
        match self {
            Self::Append => lines.push(line),
            Self::Replace(index) => {
                let old = &mut lines[index];
                let fragment = old.text.split_whitespace().collect::<Vec<_>>();
                let complete = line.text.split_whitespace().collect::<Vec<_>>();
                if !fragment.is_empty()
                    && fragment.len() < complete.len()
                    && complete
                        .windows(fragment.len())
                        .filter(|words| *words == fragment.as_slice())
                        .take(2)
                        .count()
                        == 1
                {
                    *old = line;
                }
            }
            Self::RereadCyrillic(index) => {
                let previous = &lines[index];
                if line.confidence_milli >= MIN_NATIVE_CYRILLIC_CONFIDENCE
                    && line
                        .confidence_milli
                        .saturating_sub(previous.confidence_milli)
                        >= MIN_CYRILLIC_CONFIDENCE_GAIN
                    && matches_cyrillic_prose(&previous.text, &line.text)
                {
                    lines[index] = line;
                }
            }
            Self::ReplaceClipped(index) => {
                let old = lines[index]
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let complete = line.text.split_whitespace().collect::<Vec<_>>().join(" ");
                // A resized crop can cut into both end words. Require the
                // recovered line to preserve a substantial, unique fragment.
                if old.len() < complete.len() && complete.match_indices(&old).take(2).count() == 1 {
                    lines[index] = line;
                }
            }
        }
    }
}

impl SeamRetry {
    fn covers(self, rect: PhysicalRect) -> bool {
        let (extent, cross) = self.axis.spans(rect);
        let (expected, expected_cross) = self.axis.spans(self.bounds);
        let tolerance =
            ((expected_cross.1 - expected_cross.0) / 2).max(i64::from(INNER_EDGE_GUARD));
        aligned_cross_spans(cross, expected_cross)
            && extent.0 < self.shared_span.0
            && extent.1 > self.shared_span.1
            && extent.0 <= expected.0 + tolerance
            && extent.1 >= expected.1 - tolerance
    }

    fn target(self, rect: PhysicalRect, lines: &[OcrLine]) -> Option<ReadingTarget> {
        let (extent, cross) = self.axis.spans(rect);
        let mut overlaps = lines.iter().enumerate().filter_map(|(index, line)| {
            let (line_extent, line_cross) = self.axis.spans(line.bounds);
            (line_extent.0.max(extent.0) < line_extent.1.min(extent.1)
                && line_cross.0.max(cross.0) < line_cross.1.min(cross.1))
            .then_some((index, line.ocr_readings_disagree, line_extent, line_cross))
        });
        let Some((index, disagreement, old, old_cross)) = overlaps.next() else {
            return Some(ReadingTarget::Append);
        };
        // Require only one contained detection which could have come from
        // either side of the seam. A line crossing both edges is complete
        // enough that a different reading would be ambiguous.
        (!disagreement
            && overlaps.next().is_none()
            && old.0 >= extent.0
            && old.1 <= extent.1
            && old_cross.0 >= cross.0
            && old_cross.1 <= cross.1
            && aligned_cross_spans(old_cross, cross)
            && (old.0 >= self.shared_span.0 || old.1 <= self.shared_span.1)
            && (old.1 - old.0) * 4 <= (extent.1 - extent.0) * 3)
            .then_some(ReadingTarget::Replace(index))
    }
}

fn seam_retry(first: SeamFragment, second: SeamFragment, size: (u32, u32)) -> Option<SeamRetry> {
    if !first.trailing || second.trailing || first.axis != second.axis {
        return None;
    }
    let axis = first.axis;
    let (seam_start, seam_end) = axis.shared_inner_edges(first.tile, second.tile)?;
    let (a, a_cross) = axis.spans(first.bounds);
    let (b, b_cross) = axis.spans(second.bounds);
    if a.0 >= seam_start || b.1 <= seam_end || !aligned_cross_spans(a_cross, b_cross) {
        return None;
    }

    let x = first.bounds.x.min(second.bounds.x);
    let y = first.bounds.y.min(second.bounds.y);
    let right = (i64::from(first.bounds.x) + i64::from(first.bounds.width))
        .max(i64::from(second.bounds.x) + i64::from(second.bounds.width));
    let bottom = (i64::from(first.bounds.y) + i64::from(first.bounds.height))
        .max(i64::from(second.bounds.y) + i64::from(second.bounds.height));
    let bounds = PhysicalRect {
        x,
        y,
        width: u32::try_from(right - i64::from(x)).ok()?,
        height: u32::try_from(bottom - i64::from(y)).ok()?,
    };
    let padding = (a_cross.1 - a_cross.0)
        .max(b_cross.1 - b_cross.0)
        .saturating_mul(2)
        .clamp(16, 64) as u32;
    let x = u32::try_from(x).ok()?.saturating_sub(padding);
    let y = u32::try_from(y).ok()?.saturating_sub(padding);
    let right = u32::try_from(right)
        .ok()?
        .saturating_add(padding)
        .min(size.0);
    let bottom = u32::try_from(bottom)
        .ok()?
        .saturating_add(padding)
        .min(size.1);
    let tile = Tile {
        x,
        y,
        width: right - x,
        height: bottom - y,
    };
    (tile.width.max(tile.height) <= DETECTION_SIDE_LIMIT && tile.pixels() <= MAX_SEAM_WINDOW_PIXELS)
        .then_some(SeamRetry {
            tile,
            bounds,
            axis,
            shared_span: (seam_start, seam_end),
        })
}

fn seam_retries(fragments: &[SeamFragment], size: (u32, u32), lines: &[OcrLine]) -> Vec<SeamRetry> {
    let mut retries: Vec<SeamRetry> = Vec::new();
    for &first in fragments {
        for &second in fragments {
            if let Some(retry) = seam_retry(first, second, size)
                && !retries
                    .iter()
                    .any(|seen| same_source_line(seen.bounds, retry.bounds))
                && retry.target(retry.bounds, lines).is_some()
            {
                retries.push(retry);
                if retries.len() == MAX_SEAM_WINDOWS {
                    return retries;
                }
            }
        }
    }
    retries
}

fn same_source_line(a: PhysicalRect, b: PhysicalRect) -> bool {
    let shared = |a: i32, a_span: u32, b: i32, b_span: u32| {
        let (a, b) = (i64::from(a), i64::from(b));
        let overlap = (a + i64::from(a_span)).min(b + i64::from(b_span)) - a.max(b);
        overlap > 0 && 2 * overlap >= i64::from(a_span.min(b_span))
    };
    shared(a.x, a.width, b.x, b.width) && shared(a.y, a.height, b.y, b.height)
}

fn reading_target(
    retry: Option<(SeamRetry, ReadingTarget)>,
    rect: PhysicalRect,
    lines: &[OcrLine],
    auto_language: bool,
) -> Option<ReadingTarget> {
    if let Some((retry, target)) = retry {
        return (retry.covers(rect) && retry.target(rect, lines) == Some(target)).then_some(target);
    }

    let mut overlaps = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| same_source_line(rect, line.bounds));
    let Some((index, old)) = overlaps.next() else {
        return Some(ReadingTarget::Append);
    };
    if old.ocr_readings_disagree || overlaps.next().is_some() {
        return None;
    }
    let (extent, cross) = Axis::X.spans(rect);
    let (old_extent, old_cross) = Axis::X.spans(old.bounds);
    let substantial_fragment = old
        .text
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .take(MIN_CLIPPED_FRAGMENT_ALPHANUMERICS)
        .count()
        == MIN_CLIPPED_FRAGMENT_ALPHANUMERICS;
    if substantial_fragment
        && extent.1 - extent.0 >= 3 * (cross.1 - cross.0)
        && old_extent.0 >= extent.0
        && old_extent.1 <= extent.1
        && aligned_cross_spans(old_cross, cross)
        && (old_extent.1 - old_extent.0) * 4 <= (extent.1 - extent.0) * 3
    {
        return Some(ReadingTarget::ReplaceClipped(index));
    }

    // A weak reading can occupy the correct box even when the frame-wide
    // recognizer chose the wrong script. Recheck only plain look-alike prose.
    (auto_language
        && old.confidence_milli <= MAX_WEAK_LATIN_CONFIDENCE
        && tightly_overlaps(rect, old.bounds)
        && weak_latin_prose(&old.text))
    .then_some(ReadingTarget::RereadCyrillic(index))
}

fn tightly_overlaps(candidate: PhysicalRect, original: PhysicalRect) -> bool {
    let (x, y) = Axis::X.spans(candidate);
    let (old_x, old_y) = Axis::X.spans(original);
    let overlap = |a: Span, b: Span| (a.1.min(b.1) - a.0.max(b.0)).max(0);
    let shared = i128::from(overlap(x, old_x)) * i128::from(overlap(y, old_y));
    let area = |rect: PhysicalRect| i128::from(rect.width) * i128::from(rect.height);
    3 * shared >= 2 * (area(candidate) + area(original) - shared)
}

fn weak_latin_prose(text: &str) -> bool {
    let mut word_count = 0;
    for word in text.split_whitespace() {
        let letters = word.chars().count();
        let lookalikes = word
            .chars()
            .filter(|&ch| crate::homoglyphs::is_lookalike(ch))
            .count();
        if !(5..=24).contains(&letters)
            || 3 * lookalikes < 2 * letters
            || !uses_family_script(ModelFamily::Latin, word)
        {
            return false;
        }
        word_count += 1;
    }
    word_count >= 3
}

fn matches_cyrillic_prose(original: &str, native: &str) -> bool {
    let original = original.split_whitespace();
    let native = native.split_whitespace();
    original.clone().count() == native.clone().count()
        && original.zip(native).all(|(latin, cyrillic)| {
            if !uses_family_script(ModelFamily::EasternSlavic, cyrillic)
                || latin.chars().count().abs_diff(cyrillic.chars().count()) > 2
            {
                return false;
            }
            let mut first = latin.chars().zip(cyrillic.chars());
            let mut last = latin.chars().rev().zip(cyrillic.chars().rev());
            first
                .next()
                .into_iter()
                .chain(last.next())
                .any(|(a, b)| crate::homoglyphs::latin_cyrillic_lookalikes(a, b))
        })
}

fn global_reading(mut line: OcrLine, tile: Tile, size: (u32, u32)) -> Option<OcrLine> {
    let mut quad = line.quad.filter(|quad| quad.is_within(line.bounds))?;
    line.bounds = candidate_rect(tile, line.bounds, size)?;
    let (x, y) = (i32::try_from(tile.x).ok()?, i32::try_from(tile.y).ok()?);
    for point in &mut quad.points {
        point.x = point.x.checked_add(x)?;
        point.y = point.y.checked_add(y)?;
    }
    line.quad = Some(quad);
    Some(line)
}

impl PpOcrAdapter {
    pub(super) fn recover_native_tiles(
        &self,
        image: &RgbaImage,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        document: &mut OcrDocument,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let size = image.dimensions();
        if size.0.max(size.1) <= DETECTION_SIDE_LIMIT {
            return Ok(());
        }
        let establish_language = document.lines.is_empty();
        let auto_language = matches!(policy, OcrLanguagePolicy::Auto);
        let mut recovered_language = None;
        let mut tile_pixels_left = MAX_TILE_PIXELS;
        let mut line_crops_left = MAX_LINE_CROPS;
        let mut line_pixels_left = MAX_LINE_PIXELS;
        let mut tiles = native_tiles(size).take(MAX_TILES);
        let mut fragments = Vec::new();
        let mut seam_windows = None;
        while let Some((tile, retry)) = tiles.next().map(|tile| (tile, None)).or_else(|| {
            seam_windows
                .get_or_insert_with(|| seam_retries(&fragments, size, &document.lines).into_iter())
                .next()
                .map(|retry| (retry.tile, Some(retry)))
        }) {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            if line_crops_left == 0 || line_pixels_left == 0 {
                break;
            }
            if tile.pixels() > tile_pixels_left {
                continue;
            }
            let retry = if let Some(retry) = retry {
                let Some(target) = retry.target(retry.bounds, &document.lines) else {
                    continue;
                };
                Some((retry, target))
            } else {
                None
            };
            tile_pixels_left -= tile.pixels();
            let tile_rgb = Arc::new(
                imageops::crop_imm(rgb, tile.x, tile.y, tile.width, tile.height).to_image(),
            );
            let crops = self.detect_selected_lines(Arc::clone(&tile_rgb), cancellation, |bounds| {
                let local = bounds_for(bounds, tile.width, tile.height);
                let Some(rect) = candidate_rect(tile, local, size) else {
                    // Both neighbouring tiles must have seen a clipped fragment.
                    if retry.is_none()
                        && fragments.len() < MAX_SEAM_FRAGMENTS
                        && let Some(fragment) = seam_fragment(tile, local, size)
                        && quad_for(bounds, tile.width, tile.height).is_some()
                    {
                        fragments.push(fragment);
                    }
                    return false;
                };
                let pixels = u64::from(rect.width) * u64::from(rect.height);
                if line_crops_left == 0
                    || pixels > line_pixels_left
                    || quad_for(bounds, tile.width, tile.height).is_none()
                    || reading_target(retry, rect, &document.lines, auto_language).is_none()
                {
                    return false;
                }
                line_crops_left -= 1;
                line_pixels_left -= pixels;
                true
            });
            let crops = match crops {
                Ok(crops) if !crops.is_empty() && (retry.is_none() || crops.len() == 1) => crops,
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Ok(_) | Err(_) => continue,
            };
            let tile_rgba =
                imageops::crop_imm(image, tile.x, tile.y, tile.width, tile.height).to_image();
            let reading =
                match self.recognize_crops(&tile_rgba, &tile_rgb, policy, crops, cancellation) {
                    Ok(reading) => reading,
                    Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                    Err(_) => continue,
                };
            if retry.is_some() && reading.lines.len() != 1 {
                continue;
            }
            let previous = document.lines.len();
            for line in reading.lines {
                if let Some(line) = global_reading(line, tile, size)
                    && let Some(target) =
                        reading_target(retry, line.bounds, &document.lines, auto_language)
                {
                    target.store(&mut document.lines, line);
                }
            }
            if establish_language && document.lines.len() > previous {
                recovered_language = Some(match recovered_language {
                    Some(ref prior) if prior != &reading.language => None,
                    _ => reading.language,
                });
            }
        }
        if establish_language && let Some(language) = recovered_language {
            document.language = language;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tiles_can_correct_an_unambiguous_weak_cross_script_reading() {
        let weak = OcrLine {
            text: "CBOOAHI TeKCTOBBI nPOLeccOp".into(),
            bounds: PhysicalRect {
                x: 2188,
                y: 1810,
                width: 281,
                height: 38,
            },
            quad: None,
            confidence_milli: 756,
            ocr_readings_disagree: false,
        };
        let native = OcrLine {
            text: "Свободный текстовый процессор".into(),
            bounds: PhysicalRect {
                x: 2192,
                y: 1815,
                width: 275,
                height: 29,
            },
            quad: None,
            confidence_milli: 987,
            ocr_readings_disagree: false,
        };
        let target = reading_target(None, native.bounds, std::slice::from_ref(&weak), true)
            .expect("an Auto native tile can reread the same weak prose line");
        let mut lines = vec![weak.clone()];
        for (text, confidence) in [
            ("Случайный полезный заголовок", 999),
            ("Свободный текстовый процессор 100", 999),
            (&native.text, 979),
        ] {
            let alternative = OcrLine {
                text: text.into(),
                confidence_milli: confidence,
                ..native.clone()
            };
            target.store(&mut lines, alternative);
            assert_eq!(lines.as_slice(), std::slice::from_ref(&weak));
        }
        target.store(&mut lines, native.clone());
        assert_eq!(lines.as_slice(), std::slice::from_ref(&native));

        let mut uncertain = weak.clone();
        uncertain.ocr_readings_disagree = true;
        let mut numbered = weak.clone();
        numbered.text.push_str(" 100");
        let mut high_confidence = weak.clone();
        high_confidence.confidence_milli = 900;
        for old in [uncertain, numbered, high_confidence] {
            assert!(reading_target(None, native.bounds, &[old], true).is_none());
        }
        assert!(reading_target(None, native.bounds, std::slice::from_ref(&weak), false).is_none());
        assert!(reading_target(None, native.bounds, &[weak.clone(), weak], true).is_none());
    }

    #[test]
    fn a_complete_native_reading_can_restore_a_single_clipped_line() {
        let complete = OcrLine {
            text: "Use your smartphone or tablet without being bound by cables.".into(),
            bounds: PhysicalRect {
                x: 2487,
                y: 1245,
                width: 832,
                height: 27,
            },
            quad: None,
            confidence_milli: 982,
            ocr_readings_disagree: false,
        };
        let fragment = OcrLine {
            text: "r smartphone or tablet without being bound by cab".into(),
            bounds: PhysicalRect {
                x: 2902,
                y: 1246,
                width: 388,
                height: 24,
            },
            quad: None,
            confidence_milli: 987,
            ocr_readings_disagree: false,
        };
        let mut lines = vec![fragment.clone()];
        let target =
            reading_target(None, complete.bounds, &lines, false).expect("repair candidate");
        let mut conflicting = complete.clone();
        conflicting.text = conflicting.text.replace("tablet", "computer");
        target.store(&mut lines, conflicting);
        assert_eq!(lines.as_slice(), std::slice::from_ref(&fragment));

        let mut other_fragment = fragment.clone();
        other_fragment.bounds.x -= 400;
        assert!(
            reading_target(None, complete.bounds, &[fragment, other_fragment], false).is_none()
        );

        target.store(&mut lines, complete.clone());
        assert_eq!(lines, [complete]);
    }

    #[test]
    fn clipped_fragments_nominate_one_native_window_for_a_long_row() {
        let size = (5120, 2880);
        let tiles = native_tiles(size).collect::<Vec<_>>();
        let (first, second) = (tiles[0], tiles[1]);
        let row = |x, y, width| PhysicalRect {
            x,
            y,
            width,
            height: 14,
        };
        let left = row(1500, 120, first.right() - 1500);
        let right = row(0, 120, 1950 - second.x);
        assert!(candidate_rect(first, left, size).is_none());
        assert!(candidate_rect(second, right, size).is_none());

        let a = seam_fragment(first, left, size).unwrap();
        let b = seam_fragment(second, right, size).unwrap();
        assert!(seam_retries(&[a], size, &[]).is_empty());
        assert!(seam_fragment(first, row(0, 120, 90), size).is_none());
        assert!(seam_fragment(second, row(30, 120, 90), size).is_none());
        let next_row = seam_fragment(second, row(0, 144, right.width), size).unwrap();
        assert!(seam_retries(&[a, next_row], size, &[]).is_empty());
        let shared_only = seam_fragment(second, row(0, 120, 90), size).unwrap();
        assert!(seam_retries(&[a, shared_only], size, &[]).is_empty());

        let retries = seam_retries(&[a, b, b], size, &[]);
        let [retry] = retries.as_slice() else {
            panic!("expected one retry for the same row");
        };
        let whole_row = row(1500, 120, 450);
        let complete_reading = OcrLine {
            text: "The complete line".into(),
            bounds: whole_row,
            quad: None,
            confidence_milli: 999,
            ocr_readings_disagree: false,
        };
        assert!(seam_retries(&[a, b], size, &[complete_reading]).is_empty());
        assert!(retry.covers(whole_row));
        assert!(!retry.covers(left));
        assert!(!retry.covers(row(1500, 144, 450)));
        assert!(retry.tile.x < 1500 && retry.tile.right() > 1950);
        let remaining_pixels =
            MAX_TILE_PIXELS - tiles.iter().map(|tile| tile.pixels()).sum::<u64>();
        assert!(retry.tile.pixels() <= remaining_pixels);
    }

    #[test]
    fn only_a_short_unambiguous_fragment_can_be_replaced_in_place() {
        let whole = PhysicalRect {
            x: 1500,
            y: 120,
            width: 450,
            height: 14,
        };
        let retry = SeamRetry {
            tile: Tile {
                x: 1472,
                y: 92,
                width: 506,
                height: 70,
            },
            bounds: whole,
            axis: Axis::X,
            shared_span: (1578, 1834),
        };
        let row = |text: &str, bounds| OcrLine {
            text: text.into(),
            bounds,
            quad: None,
            confidence_milli: 999,
            ocr_readings_disagree: false,
        };
        let fragment = row(
            "the edge",
            PhysicalRect {
                x: 1510,
                width: 210,
                ..whole
            },
        );
        let mut lines = vec![
            row("above", PhysicalRect { y: 90, ..whole }),
            fragment.clone(),
            row("below", PhysicalRect { y: 150, ..whole }),
        ];
        let target = retry.target(whole, &lines);
        assert!(matches!(target, Some(ReadingTarget::Replace(1))));
        let target = target.unwrap();
        let slightly_inset = PhysicalRect {
            x: 1504,
            width: 446,
            ..whole
        };
        let old_at_edge = row(
            "the edge",
            PhysicalRect {
                width: 200,
                ..whole
            },
        );
        assert!(retry.covers(slightly_inset));
        assert!(
            reading_target(
                Some((retry, ReadingTarget::Replace(0))),
                slightly_inset,
                &[old_at_edge],
                false,
            )
            .is_none()
        );
        for conflicting in [
            "Read The edge",
            "Read the edges",
            "Read the edge, please",
            "Read the longest edge",
            "The line the edge or the edge",
            "the edge",
        ] {
            target.store(&mut lines, row(conflicting, whole));
            assert_eq!(lines[1].text, "the edge");
        }
        for low_score in [949, 0] {
            let mut weak = row("Read the edge before continuing", whole);
            weak.confidence_milli = low_score;
            target.store(&mut lines, weak);
            assert_eq!(lines[1].text, "the edge");
        }
        let mut disagreement = row("Read the edge before continuing", whole);
        disagreement.ocr_readings_disagree = true;
        target.store(&mut lines, disagreement);
        assert_eq!(lines[1].text, "the edge");
        let mut confirmed = row("Read the edge before continuing", whole);
        confirmed.confidence_milli = 950;
        target.store(&mut lines, confirmed);
        assert_eq!(lines[0].text, "above");
        assert_eq!(lines[1].text, "Read the edge before continuing");
        assert_eq!(lines[2].text, "below");
        assert_eq!(lines[1].bounds, whole);

        for bounds in [
            PhysicalRect {
                x: 1580,
                width: 340,
                ..whole
            },
            PhysicalRect {
                x: 1577,
                width: 258,
                ..whole
            },
            PhysicalRect {
                x: 1499,
                width: 180,
                ..whole
            },
            PhysicalRect {
                y: 113,
                width: 180,
                ..whole
            },
        ] {
            assert!(retry.target(whole, &[row("the edge", bounds)]).is_none());
        }
        let contained = PhysicalRect {
            x: 1600,
            width: 100,
            ..whole
        };
        assert!(matches!(
            retry.target(whole, &[row("the edge", contained)]),
            Some(ReadingTarget::Replace(0))
        ));
        assert!(
            retry
                .target(
                    whole,
                    &[
                        fragment.clone(),
                        row(
                            "after",
                            PhysicalRect {
                                x: 1860,
                                width: 90,
                                ..whole
                            }
                        )
                    ],
                )
                .is_none()
        );
        assert!(
            retry
                .target(
                    whole,
                    &[fragment, row("nearby", PhysicalRect { y: 133, ..whole })],
                )
                .is_none()
        );
    }

    #[test]
    fn a_retried_detection_must_cross_both_internal_edges() {
        let size = (5120, 2880);
        let tiles = native_tiles(size).collect::<Vec<_>>();
        let (top, bottom) = (tiles[0], tiles[3]);
        let column = |y, height| PhysicalRect {
            x: 120,
            y,
            width: 14,
            height,
        };
        let start = bottom.y - 2;
        let end = top.bottom() + 2;
        let upper = column(start as i32, top.bottom() - start);
        let lower = column(0, end - bottom.y);
        let a = seam_fragment(top, upper, size).unwrap();
        let b = seam_fragment(bottom, lower, size).unwrap();
        let retries = seam_retries(&[a, b], size, &[]);
        let [retry] = retries.as_slice() else {
            panic!("expected one retry for the same column");
        };
        assert!(retry.covers(column(start as i32, end - start)));
        assert!(!retry.covers(upper));
        assert!(!retry.covers(column(bottom.y as i32, lower.height)));
        assert!(
            seam_fragment(
                top,
                PhysicalRect {
                    x: top.right() as i32 - 14,
                    ..upper
                },
                size,
            )
            .is_none()
        );
    }

    #[test]
    fn native_tiles_cover_a_5k_capture_and_share_text_at_internal_edges() {
        let size = (5120, 2880);
        let tiles = native_tiles(size).collect::<Vec<_>>();
        assert_eq!(tiles.len(), 6);
        assert!(tiles.iter().map(|tile| tile.pixels()).sum::<u64>() <= MAX_TILE_PIXELS);
        assert!(
            tiles
                .iter()
                .all(|tile| tile.width.max(tile.height) <= DETECTION_SIDE_LIMIT)
        );
        assert_eq!((tiles[0].x, tiles[0].y), (0, 0));
        assert_eq!((tiles[5].right(), tiles[5].bottom()), size);

        let [first, second, ..] = tiles.as_slice() else {
            unreachable!();
        };
        let shared_left = second.x + 30;
        let width = 90;
        let row = |x| PhysicalRect {
            x,
            y: 120,
            width,
            height: 14,
        };
        let first_view = candidate_rect(*first, row(shared_left as i32), size).unwrap();
        let second_view = candidate_rect(*second, row(30), size).unwrap();
        assert_eq!(first_view, second_view);
        assert!(same_source_line(first_view, second_view));
        assert!(!same_source_line(
            first_view,
            PhysicalRect {
                y: 133,
                ..second_view
            }
        ));

        let local = row(30);
        let quad = rust_protocol::PhysicalQuad {
            points: [(30, 120), (120, 120), (120, 134), (30, 134)]
                .map(|(x, y)| rust_protocol::PhysicalPoint { x, y }),
        };
        let reading = global_reading(
            OcrLine {
                text: "00000".into(),
                bounds: local,
                quad: Some(quad),
                confidence_milli: 999,
                ocr_readings_disagree: false,
            },
            *second,
            size,
        )
        .unwrap();
        assert_eq!(reading.text, "00000");
        assert_eq!(reading.bounds, first_view);
        assert!(reading.quad.unwrap().is_within(first_view));

        let cut = row((first.width - width) as i32);
        assert!(candidate_rect(*first, cut, size).is_none());
        let crop_edge = row(0);
        assert!(candidate_rect(*first, crop_edge, size).is_some());
    }
}
