use rust_ocr_engine::is_russian_read_more_label;
use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::PhysicalRect;

/// Both rectangles are OCR coordinates relative to the captured image. Pass the body's
/// last line fragment and a separately recognized continuation link. Return the
/// original pixel strip through the fade, up to the measured start of the link.
/// The returned region provides no evidence about the hidden characters.
pub(crate) fn faded_ending_preview(
    frame: &RgbaFrame,
    body: PhysicalRect,
    link: PhysicalRect,
    link_text: &str,
) -> Option<PhysicalRect> {
    if !is_russian_read_more_label(link_text) {
        return None;
    }
    let inside = |rect: PhysicalRect| {
        rect.x >= 0
            && rect.y >= 0
            && i64::from(rect.x) + i64::from(rect.width) <= i64::from(frame.rect.width)
            && i64::from(rect.y) + i64::from(rect.height) <= i64::from(frame.rect.height)
    };
    let height = body.height.min(link.height);
    if !inside(body)
        || !inside(link)
        || !(12..=48).contains(&height)
        || body.height.max(link.height) > height * 4 / 3
        || body.width < 2 * height
        || !(2 * height..=7 * height).contains(&link.width)
    {
        return None;
    }
    let band = (height + 2) / 4;
    let body_right = body.x as u32 + body.width;
    let link_left = link.x as u32;
    let top = (body.y as u32).max(link.y as u32);
    let bottom = (body.y as u32 + body.height).min(link.y as u32 + link.height);
    if body_right.abs_diff(link_left) > 2 * band
        || bottom.saturating_sub(top) * 4 < body.height.max(link.height) * 3
    {
        return None;
    }
    let ys = top + 1..bottom - 1;
    let link_ink = (link_left..link_left + 2 * band).find(|&x| {
        ys.clone()
            .filter(|&y| {
                frame.pixel(x, y).is_some_and(|[r, g, b, a]| {
                    a == 255 && b >= 245 && b.saturating_sub(r.max(g)) >= 75
                })
            })
            .take(2)
            .count()
            == 2
    })?;
    let left = link_ink.saturating_sub(10 * band).max(body.x as u32);
    let width = (link_ink - left) as usize;

    // A green-channel minimum per column measures the darkest stroke, so a narrow
    // letter does not look faded just because its neighbors are whitespace. Also
    // require a sample of the same light, neutral background in every column.
    let mut darkest = Vec::with_capacity(width);
    let mut backgrounds = Vec::with_capacity(width);
    for x in left..link_ink {
        let mut dark = 255;
        let mut light = 0;
        for y in ys.clone() {
            let Some([r, g, b, 255]) = frame.pixel(x, y) else {
                return None;
            };
            dark = dark.min(g);
            if r.max(g).max(b) - r.min(g).min(b) <= 8 {
                light = light.max(g);
            }
        }
        darkest.push(dark);
        backgrounds.push(light);
    }
    if backgrounds.is_empty() {
        return None;
    }
    backgrounds.sort_unstable();
    let background = backgrounds[backgrounds.len() / 2];
    if background < 200
        || backgrounds
            .iter()
            .any(|&value| background.abs_diff(value) > 8)
    {
        return None;
    }
    for value in &mut darkest {
        *value = background.saturating_sub(*value);
    }
    fading_contrast(&darkest, band as usize).then_some(PhysicalRect {
        width: link_ink - body.x as u32,
        ..body
    })
}

fn fading_contrast(columns_before_link: &[u8], band: usize) -> bool {
    let Some(last) = columns_before_link
        .iter()
        .rposition(|&contrast| contrast >= 8)
    else {
        return false;
    };
    let end = last + 1;
    let distance_to_link = columns_before_link.len() - last;
    if !(2..=3 * band).contains(&distance_to_link) || end < 7 * band {
        return false;
    }
    let body_ink = &columns_before_link[end - 7 * band..end - 3 * band];
    let preceding = &columns_before_link[end - 2 * band..end - band];
    let tip = &columns_before_link[end - band..end];
    let peak = |columns: &[u8]| u16::from(columns.iter().copied().max().unwrap_or(0));
    let has_strokes =
        |columns: &[u8]| columns.iter().filter(|&&value| value >= 12).take(2).count() == 2;
    let reference = peak(body_ink);
    let middle = peak(preceding);
    let edge = peak(tip);
    // Require two successive drops in the strongest ink, and multiple visible
    // columns at the tip. Plain whitespace after an abruptly clipped glyph fails.
    reference >= 120
        && has_strokes(preceding)
        && has_strokes(tip)
        && edge >= 16
        && middle >= edge + 16
        && 3 * middle <= 2 * reference
        && 2 * edge <= middle + 10
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: PhysicalRect = PhysicalRect {
        x: 2,
        y: 3,
        width: 67,
        height: 18,
    };
    const LINK: PhysicalRect = PhysicalRect {
        x: 69,
        y: 3,
        width: 64,
        height: 18,
    };

    fn fixture(ending: &[u8]) -> RgbaFrame {
        let rect = PhysicalRect {
            x: -200,
            y: 41,
            width: 150,
            height: 35,
        };
        let stride = rect.width * 4 + 8;
        let mut pixels = vec![255; (stride * rect.height) as usize];
        let mut paint = |x: usize, y: usize, color: [u8; 3]| {
            let offset = y * stride as usize + 4 * x;
            pixels[offset..offset + 3].copy_from_slice(&color);
        };
        for x in 9..50 {
            if x % 5 != 0 {
                for y in 9..15 {
                    paint(x, y, [35; 3]);
                }
            }
        }
        for (i, &contrast) in ending.iter().enumerate() {
            for y in 9..15 {
                paint(52 + i, y, [255 - contrast; 3]);
            }
        }
        for x in 72..116 {
            if x % 5 != 0 {
                for y in 9..15 {
                    paint(x, y, [84, 125, 255]);
                }
            }
        }
        RgbaFrame::try_new(rect, stride, pixels).unwrap()
    }

    #[test]
    fn warns_for_fading_ink_before_a_recognized_inline_link() {
        let frame = fixture(&[0, 0, 0, 0, 60, 101, 106, 89, 75, 56, 44, 3, 16, 17, 9]);
        let through_fade = PhysicalRect { width: 70, ..BODY };
        for label in ["Читать ещё", "  читать  еще "] {
            assert_eq!(
                faded_ending_preview(&frame, BODY, LINK, label),
                Some(through_fade)
            );
        }
        for label in ["ещё", "Читать ещё отзывы", "Читать eщё", "Читать…"]
        {
            assert_eq!(faded_ending_preview(&frame, BODY, LINK, label), None);
        }
    }

    #[test]
    fn ordinary_endings_punctuation_and_an_abrupt_cut_do_not_warn() {
        for ending in [
            [220, 0, 0, 0, 0, 95, 115, 0, 0, 200, 5, 0, 44, 212, 0],
            [0, 0, 0, 0, 212, 0, 0, 0, 0, 212, 0, 0, 0, 0, 212],
            [218, 217, 0, 0, 0, 215, 219, 90, 210, 0, 0, 0, 0, 0, 0],
        ] {
            assert_eq!(
                faded_ending_preview(&fixture(&ending), BODY, LINK, "Читать ещё"),
                None
            );
        }
    }

    #[test]
    fn requires_link_ink_same_line_and_an_unobscured_light_background() {
        let mut frame = fixture(&[0, 0, 0, 0, 60, 101, 106, 89, 75, 56, 44, 3, 16, 17, 9]);
        for link in [
            PhysicalRect { y: 16, ..LINK },
            PhysicalRect { x: 84, ..LINK },
            PhysicalRect { x: -1, ..LINK },
        ] {
            assert_eq!(faded_ending_preview(&frame, BODY, link, "Читать ещё"), None);
        }
        for y in 3..21 {
            for x in 50..67 {
                let offset = (y * frame.stride as usize) + 4 * x;
                if frame.pixels[offset + 1] == 255 {
                    frame.pixels[offset] = 145;
                }
            }
        }
        assert_eq!(faded_ending_preview(&frame, BODY, LINK, "Читать ещё"), None);
        let mut frame = fixture(&[0, 0, 0, 0, 60, 101, 106, 89, 75, 56, 44, 3, 16, 17, 9]);
        for pixel in frame.pixels.chunks_exact_mut(4) {
            if pixel[..3] == [84, 125, 255] {
                pixel[..3].copy_from_slice(&[90; 3]);
            }
        }
        assert_eq!(faded_ending_preview(&frame, BODY, LINK, "Читать ещё"), None);
    }
}
