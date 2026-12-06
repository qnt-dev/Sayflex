use std::sync::Arc;

use image::{RgbImage, RgbaImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalRect};

use super::{
    CancellationToken, DETECTION_SIDE_LIMIT, OcrDocument, OcrError, PpOcrAdapter, bounds_for,
    quad_for,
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

fn candidate_rect(
    tile: Tile,
    local: PhysicalRect,
    (width, height): (u32, u32),
) -> Option<PhysicalRect> {
    let (x, y) = (u32::try_from(local.x).ok()?, u32::try_from(local.y).ok()?);
    let (right, bottom) = (x.checked_add(local.width)?, y.checked_add(local.height)?);
    if local.width == 0
        || local.height == 0
        || right > tile.width
        || bottom > tile.height
        || (tile.x != 0 && x < INNER_EDGE_GUARD)
        || (tile.y != 0 && y < INNER_EDGE_GUARD)
        || (tile.right() < width && right > tile.width.saturating_sub(INNER_EDGE_GUARD))
        || (tile.bottom() < height && bottom > tile.height.saturating_sub(INNER_EDGE_GUARD))
    {
        return None;
    }
    Some(PhysicalRect {
        x: i32::try_from(tile.x + x).ok()?,
        y: i32::try_from(tile.y + y).ok()?,
        ..local
    })
}

fn same_source_line(a: PhysicalRect, b: PhysicalRect) -> bool {
    let shared = |a: i32, a_span: u32, b: i32, b_span: u32| {
        let (a, b) = (i64::from(a), i64::from(b));
        let overlap = (a + i64::from(a_span)).min(b + i64::from(b_span)) - a.max(b);
        overlap > 0 && 2 * overlap >= i64::from(a_span.min(b_span))
    };
    shared(a.x, a.width, b.x, b.width) && shared(a.y, a.height, b.y, b.height)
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
        let mut recovered_language = None;
        let mut tile_pixels_left = MAX_TILE_PIXELS;
        let mut line_crops_left = MAX_LINE_CROPS;
        let mut line_pixels_left = MAX_LINE_PIXELS;
        for tile in native_tiles(size).take(MAX_TILES) {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            if line_crops_left == 0 || line_pixels_left == 0 {
                break;
            }
            if tile.pixels() > tile_pixels_left {
                continue;
            }
            tile_pixels_left -= tile.pixels();
            let tile_rgb = Arc::new(
                imageops::crop_imm(rgb, tile.x, tile.y, tile.width, tile.height).to_image(),
            );
            let crops = self.detect_selected_lines(Arc::clone(&tile_rgb), cancellation, |bounds| {
                let local = bounds_for(bounds, tile.width, tile.height);
                let Some(rect) = candidate_rect(tile, local, size) else {
                    return false;
                };
                let pixels = u64::from(rect.width) * u64::from(rect.height);
                if line_crops_left == 0
                    || pixels > line_pixels_left
                    || quad_for(bounds, tile.width, tile.height).is_none()
                    || document
                        .lines
                        .iter()
                        .any(|line| same_source_line(rect, line.bounds))
                {
                    return false;
                }
                line_crops_left -= 1;
                line_pixels_left -= pixels;
                true
            });
            let crops = match crops {
                Ok(crops) if !crops.is_empty() => crops,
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
            let previous = document.lines.len();
            for line in reading.lines {
                if line.confidence_milli >= MIN_RECOVERED_CONFIDENCE
                    && !line.ocr_readings_disagree
                    && !line.text.trim().is_empty()
                    && let Some(line) = global_reading(line, tile, size)
                    && !document
                        .lines
                        .iter()
                        .any(|seen| same_source_line(line.bounds, seen.bounds))
                {
                    document.lines.push(line);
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
