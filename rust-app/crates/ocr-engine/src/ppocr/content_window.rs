use image::RgbaImage;
use rust_protocol::{OcrLine, PhysicalRect};

use super::{CancellationToken, DETECTION_SIDE_LIMIT, OcrError};

const CONTEXT_PADDING: u32 = 40;

pub(super) fn select(
    image: &RgbaImage,
    cancellation: &CancellationToken,
) -> Result<Option<PhysicalRect>, OcrError> {
    let (width, height) = image.dimensions();
    // At this size the detector would halve the resolution before reading.
    if width == 0 || height == 0 || width.max(height) < 2 * DETECTION_SIDE_LIMIT {
        return Ok(None);
    }

    let background = image.get_pixel(0, 0).0;
    if [(width - 1, 0), (0, height - 1), (width - 1, height - 1)]
        .iter()
        .any(|&(x, y)| image.get_pixel(x, y).0 != background)
    {
        return Ok(None);
    }

    // Keep every pixel that differs from the background, including faint
    // marks well outside the main content. Work at the original resolution.
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (y, row) in image.as_raw().chunks_exact(width as usize * 4).enumerate() {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let mut pixels = row.chunks_exact(4);
        let Some(first) = pixels.clone().position(|pixel| pixel != background) else {
            continue;
        };
        let last = pixels
            .rposition(|pixel| pixel != background)
            .unwrap_or(first);
        left = left.min(first as u32);
        right = right.max(last as u32 + 1);
        top = top.min(y as u32);
        bottom = y as u32 + 1;
        if right - left > DETECTION_SIDE_LIMIT || bottom - top > DETECTION_SIDE_LIMIT {
            return Ok(None);
        }
    }
    if bottom == 0 {
        return Ok(None);
    }

    let left = left.saturating_sub(CONTEXT_PADDING);
    let top = top.saturating_sub(CONTEXT_PADDING);
    let right = right.saturating_add(CONTEXT_PADDING).min(width);
    let bottom = bottom.saturating_add(CONTEXT_PADDING).min(height);
    let width = right - left;
    let height = bottom - top;
    Ok(
        (width.max(height) <= DETECTION_SIDE_LIMIT).then_some(PhysicalRect {
            x: left as i32,
            y: top as i32,
            width,
            height,
        }),
    )
}

pub(super) fn restore_positions(lines: &mut [OcrLine], window: PhysicalRect) {
    for line in lines {
        line.bounds.x += window.x;
        line.bounds.y += window.y;
        if let Some(quad) = &mut line.quad {
            for point in &mut quad.points {
                point.x += window.x;
                point.y += window.y;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;
    use rust_protocol::{PhysicalPoint, PhysicalQuad};

    use super::*;

    const PAPER: Rgba<u8> = Rgba([247, 247, 247, 255]);
    const INK: Rgba<u8> = Rgba([246, 247, 247, 255]);

    #[test]
    fn keeps_even_a_faint_outlying_mark_and_padding_inside_the_native_window() {
        let mut image = RgbaImage::from_pixel(5120, 200, PAPER);
        image.put_pixel(2200, 60, INK);
        image.put_pixel(2300, 80, INK);
        image.put_pixel(2340, 90, INK);

        assert_eq!(
            select(&image, &CancellationToken::default()).unwrap(),
            Some(PhysicalRect {
                x: 2160,
                y: 20,
                width: 221,
                height: 111,
            })
        );
    }

    #[test]
    fn leaves_wide_content_and_nonuniform_margins_to_the_full_frame_pipeline() {
        let cancellation = CancellationToken::default();
        let mut image = RgbaImage::from_pixel(5120, 90, PAPER);
        assert_eq!(select(&image, &cancellation).unwrap(), None);
        image.put_pixel(1500, 60, INK);
        image.put_pixel(4200, 60, INK);
        assert_eq!(select(&image, &cancellation).unwrap(), None);
        image.put_pixel(1500, 60, PAPER);
        image.put_pixel(5119, 0, INK);
        assert_eq!(select(&image, &cancellation).unwrap(), None);
    }

    #[test]
    fn restores_capture_coordinates_for_the_rectangle_and_polygon() {
        let window = PhysicalRect {
            x: 2160,
            y: 20,
            width: 221,
            height: 111,
        };
        let local = PhysicalRect {
            x: 10,
            y: 40,
            width: 30,
            height: 12,
        };
        let mut lines = [OcrLine {
            text: "Screen text".into(),
            bounds: local,
            quad: Some(PhysicalQuad {
                points: [
                    PhysicalPoint { x: 10, y: 40 },
                    PhysicalPoint { x: 40, y: 40 },
                    PhysicalPoint { x: 40, y: 52 },
                    PhysicalPoint { x: 10, y: 52 },
                ],
            }),
            confidence_milli: 990,
            ocr_readings_disagree: false,
        }];
        restore_positions(&mut lines, window);
        assert_eq!(lines[0].bounds.x, 2170);
        assert_eq!(lines[0].bounds.y, 60);
        assert!(lines[0].quad.unwrap().is_within(lines[0].bounds));
    }
}
