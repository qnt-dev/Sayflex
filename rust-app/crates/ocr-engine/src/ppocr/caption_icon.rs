use std::sync::Arc;

use image::RgbImage;
use rust_protocol::{OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

use super::{CancellationToken, ModelFamily, OcrError, PpOcrAdapter, confidence_milli};

impl PpOcrAdapter {
    pub(super) fn reread_caption_after_icon(
        &self,
        image: &RgbImage,
        lines: &mut Vec<OcrLine>,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let candidate = match lines.as_slice() {
            [icon, caption, ..] if icon.text == ":" => {
                caption_after_icon(image, icon, caption).map(|(bounds, text)| (1, bounds, text))
            }
            [caption, ..] => {
                caption_with_icon(image, caption).map(|(bounds, text)| (0, bounds, text))
            }
            [] => None,
        };
        let Some((index, bounds, expected)) = candidate else {
            return Ok(());
        };
        let caption = &lines[index];
        let (top, height) = if index == 0 {
            caption_ink_band(image, bounds)
        } else {
            (bounds.y as u32, bounds.height)
        };
        let crop = Arc::new(
            image::imageops::crop_imm(image, bounds.x as u32, top, bounds.width, height).to_image(),
        );
        let mut confidence = caption.confidence_milli;
        for family in [ModelFamily::English, ModelFamily::Latin] {
            match self.read_images(family, vec![Arc::clone(&crop)], cancellation) {
                Ok(readings) => {
                    let [(text, score)] = readings.as_slice() else {
                        return Ok(());
                    };
                    let confirmed = confidence_milli(Some(*score));
                    #[cfg(test)]
                    if std::env::var_os("SAYFLEX_QA_OCR_CAPTION_CASE").is_some() {
                        eprintln!(
                            "caption reread {family:?} at {bounds:?} band={top}+{height}: {text:?} ({confirmed})"
                        );
                    }
                    if text != expected || confirmed < super::CONFIRMED_WORD_MIN_CONFIDENCE {
                        return Ok(());
                    }
                    confidence = confidence.min(confirmed);
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(_) => return Ok(()),
            }
        }
        let expected = expected.to_owned();
        let caption = &mut lines[index];
        caption.text = expected;
        caption.confidence_milli = confidence;
        caption.bounds = bounds;
        if let Some(quad) = &mut caption.quad {
            quad.points[0].x = bounds.x;
            quad.points[3].x = bounds.x;
        }
        if index == 1 {
            lines.remove(0);
        }
        Ok(())
    }
}

fn caption_after_icon<'a>(
    image: &RgbImage,
    icon: &OcrLine,
    caption: &'a OcrLine,
) -> Option<(PhysicalRect, &'a str)> {
    let title = caption.bounds;
    let place = icon.bounds;
    let suffix = caption.text.strip_prefix('1')?;
    if icon.text != ":"
        || icon.confidence_milli > 700
        || caption.ocr_readings_disagree
        || !suffix.starts_with(|c: char| c.is_ascii_uppercase())
        || !suffix.contains(' ')
        || !suffix.is_ascii()
        || !rectangular(caption.quad, title)
        || !(12..=48).contains(&place.height)
        || place.width < 8
        || place.width > place.height + place.height / 4
        || title.height < place.height / 2
        || title.height > 2 * place.height
    {
        return None;
    }
    let (left, top, caption_left, caption_top) = (
        u32::try_from(place.x).ok()?,
        u32::try_from(place.y).ok()?,
        u32::try_from(title.x).ok()?,
        u32::try_from(title.y).ok()?,
    );
    let right = left.checked_add(place.width)?;
    let icon_bottom = top.checked_add(place.height)?;
    let caption_right = caption_left.checked_add(title.width)?;
    let caption_bottom = caption_top.checked_add(title.height)?;
    let gap_right = right.checked_add((place.height / 7).clamp(2, 6))?;
    if left > place.height
        || top > place.height / 3
        || top.abs_diff(caption_top) > 2
        || caption_left <= left
        || caption_left >= right
        || right - caption_left > place.width / 2
        || gap_right >= caption_right
        || caption_right > image.width()
        || icon_bottom.max(caption_bottom) > image.height()
    {
        return None;
    }
    // A colored icon and the neutral space after it must both be visible.
    // In particular, do not remove a real digit that sits in the gap.
    let [r, g, b] = image.get_pixel(right, caption_top).0;
    let light = r.min(g).min(b);
    if light < 200
        || r.max(g).max(b) - light > 6
        || (caption_top..caption_bottom).any(|y| {
            (right..gap_right).any(|x| {
                image
                    .get_pixel(x, y)
                    .0
                    .iter()
                    .any(|c| c.abs_diff(light) > 8)
            })
        })
    {
        return None;
    }
    let mut chromatic = [0; 3];
    for y in top..icon_bottom {
        for x in left..right {
            let [r, g, b] = image.get_pixel(x, y).0;
            let peak = r.max(g).max(b);
            let saturation = peak - r.min(g).min(b);
            if x >= caption_left && peak < 180 && saturation <= 16 {
                return None;
            }
            if saturation >= 48 {
                let channel = [r, g, b].iter().position(|&value| value == peak)?;
                chromatic[channel] += 1;
            }
        }
    }
    if chromatic.iter().filter(|&&count| count >= 4).count() < 2 {
        return None;
    }
    Some((
        PhysicalRect {
            x: gap_right.try_into().ok()?,
            y: title.y,
            width: caption_right - gap_right,
            height: title.height,
        },
        suffix,
    ))
}

/// Sometimes OCR reads the caption correctly but includes the icon in its
/// rectangle. Verify the empty band before the first letter to keep that icon
/// outside the area that will be replaced by the translation.
fn caption_with_icon<'a>(
    image: &RgbImage,
    caption: &'a OcrLine,
) -> Option<(PhysicalRect, &'a str)> {
    let b = caption.bounds;
    if caption.ocr_readings_disagree
        || !caption.text.starts_with(|c: char| c.is_ascii_uppercase())
        || !caption.text.is_ascii()
        || !caption.text.contains(' ')
        || !(16..=48).contains(&b.height)
        || b.width < 5 * b.height
        || !(0..=4).contains(&b.y)
        || !(0..=i32::try_from(b.height / 3).ok()?).contains(&b.x)
        || !caption.quad.is_some_and(|quad| {
            let [a, b, c, d] = quad.points;
            a.x.abs_diff(d.x) <= 2
                && b.x.abs_diff(c.x) <= 2
                && a.y.abs_diff(b.y) <= 3
                && c.y.abs_diff(d.y) <= 3
        })
    {
        return None;
    }
    let (left, top) = (u32::try_from(b.x).ok()?, u32::try_from(b.y).ok()?);
    let right = left.checked_add(b.width)?;
    let bottom = top.checked_add(b.height)?;
    if right > image.width() || bottom > image.height() {
        return None;
    }
    let probe_end = left + b.height;
    let [r, g, blue] = image.get_pixel(probe_end, top).0;
    let background = r.min(g).min(blue);
    if background < 200 || r.max(g).max(blue) - background > 6 {
        return None;
    }
    let mut hues = [0; 3];
    let (mut color_left, mut color_right) = (probe_end, left);
    for x in left..probe_end {
        for y in top..bottom {
            let colors = image.get_pixel(x, y).0;
            let peak = *colors.iter().max()?;
            if peak - colors.iter().min()? >= 48 {
                let channel = colors.iter().position(|&value| value == peak)?;
                hues[channel] += 1;
                color_left = color_left.min(x);
                color_right = color_right.max(x + 1);
            }
        }
    }
    if hues.iter().filter(|&&count| count >= 4).count() < 2
        || color_right.saturating_sub(color_left) < 8
    {
        return None;
    }
    let gap = (b.height / 6).clamp(4, 8);
    let gap_left = (color_right..=color_right + 2).find(|&x| {
        x + gap <= probe_end
            && (top..bottom).all(|y| {
                (x..x + gap).all(|px| {
                    image
                        .get_pixel(px, y)
                        .0
                        .iter()
                        .all(|c| c.abs_diff(background) <= 8)
                })
            })
    })?;
    let x = gap_left + gap;
    Some((
        PhysicalRect {
            x: x.try_into().ok()?,
            y: b.y,
            width: right - x,
            height: b.height,
        },
        caption.text.as_str(),
    ))
}

/// Avoid feeding the entire title bar's vertical padding into the recognizer.
/// Leave the OCR bounds alone; only the private verification crop is tighter.
fn caption_ink_band(image: &RgbImage, bounds: PhysicalRect) -> (u32, u32) {
    let (left, top) = (bounds.x as u32, bounds.y as u32);
    let bottom = top + bounds.height;
    let has_ink = |&y: &u32| {
        (left..left + bounds.width)
            .filter(|&x| {
                image
                    .get_pixel(x, y)
                    .0
                    .into_iter()
                    .max()
                    .is_some_and(|c| c < 160)
            })
            .take(2)
            .count()
            == 2
    };
    (top..bottom)
        .find(has_ink)
        .zip((top..bottom).rev().find(has_ink))
        .map_or((top, bounds.height), |(first, last)| {
            let from = first.saturating_sub(2).max(top);
            let to = (last + 3).min(bottom);
            (from, to - from)
        })
}

fn rectangular(quad: Option<PhysicalQuad>, rect: PhysicalRect) -> bool {
    let right = i64::from(rect.x) + i64::from(rect.width);
    let bottom = i64::from(rect.y) + i64::from(rect.height);
    let expected = [
        (i64::from(rect.x), i64::from(rect.y)),
        (right, i64::from(rect.y)),
        (right, bottom),
        (i64::from(rect.x), bottom),
    ];
    quad.is_some_and(|quad| {
        expected
            .into_iter()
            .zip(quad.points)
            .all(|((x, y), PhysicalPoint { x: px, y: py })| {
                (x, y) == (i64::from(px), i64::from(py))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OcrEngine, PpOcrModelPaths};
    use image::Rgb;
    use rust_protocol::OcrLanguagePolicy;
    use std::path::PathBuf;

    fn line(text: &str, x: i32, width: u32, confidence_milli: u16) -> OcrLine {
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x,
                y: 1,
                width,
                height: 15,
            },
            quad: Some(PhysicalQuad {
                points: [
                    PhysicalPoint { x, y: 1 },
                    PhysicalPoint {
                        x: x + width as i32,
                        y: 1,
                    },
                    PhysicalPoint {
                        x: x + width as i32,
                        y: 16,
                    },
                    PhysicalPoint { x, y: 16 },
                ],
            }),
            confidence_milli,
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn only_a_colored_icon_separated_by_neutral_pixels_nominates_a_caption_reread() {
        let mut image = RgbImage::from_pixel(210, 35, Rgb([243; 3]));
        let icon = line(":", 6, 18, 616);
        let caption = line("1Product 0.8.13 sample", 18, 171, 984);
        assert!(caption_after_icon(&image, &icon, &caption).is_none());
        for y in 4..14 {
            image.put_pixel(9, y, Rgb([30, 30, 200]));
            image.put_pixel(20, y, Rgb([200, 30, 30]));
        }
        assert_eq!(
            caption_after_icon(&image, &icon, &caption).map(|(bounds, text)| (bounds.x, text)),
            Some((26, "Product 0.8.13 sample")),
        );
        let wide = line(":", 6, 24, 616);
        assert!(caption_after_icon(&image, &wide, &caption).is_none());
        image.put_pixel(22, 10, Rgb([30; 3]));
        assert!(caption_after_icon(&image, &icon, &caption).is_none());
        image.put_pixel(22, 10, Rgb([243; 3]));
        image.put_pixel(25, 10, Rgb([30; 3]));
        assert!(caption_after_icon(&image, &icon, &caption).is_none());
    }

    #[test]
    #[ignore = "requires the archived Windows capture and the packaged OCR models"]
    fn recognizes_the_actual_caption_without_changing_other_rows() {
        let case = PathBuf::from(std::env::var_os("SAYFLEX_QA_OCR_CAPTION_CASE").unwrap());
        let bundle = PathBuf::from(std::env::var_os("SAYFLEX_QA_OCR_CAPTION_BUNDLE").unwrap());
        let adapter = PpOcrAdapter::load(&PpOcrModelPaths::from_bundle_root(bundle)).unwrap();
        let engine = OcrEngine::new(Arc::new(adapter));
        let image = image::open(case.join("3c451615-8463-483d-9e57-a121bee92a59.png"))
            .unwrap()
            .to_rgba8();
        let baseline: serde_json::Value =
            serde_json::from_slice(&std::fs::read(case.join("ocr-caption/second.json")).unwrap())
                .unwrap();
        let original: Vec<OcrLine> =
            serde_json::from_value(baseline["payload"]["lines"].clone()).unwrap();
        let policy =
            serde_json::from_str::<OcrLanguagePolicy>(r#"{"prefer":["en","ru"]}"#).unwrap();
        let actual = engine
            .recognize(&image, &policy, &CancellationToken::default())
            .unwrap()
            .lines;
        assert_eq!(original[0].text, ":");
        assert_eq!(original[1].text, "1SayFlex 0.8.13 capture sample");
        assert_eq!(actual[0].text, "SayFlex 0.8.13 capture sample");
        assert_eq!(
            actual[0].bounds,
            PhysicalRect {
                x: 26,
                y: 1,
                width: 163,
                height: 17
            }
        );
        assert!(rectangular(actual[0].quad, actual[0].bounds));
        assert!(actual[0].confidence_milli >= super::super::CONFIRMED_WORD_MIN_CONFIDENCE);
        assert!(actual[0].confidence_milli <= original[1].confidence_milli);
        assert_eq!(actual[1..], original[2..]);

        let clean = image::open(case.join("6b539a01-4556-475e-bc5a-172fddb16061.png"))
            .unwrap()
            .to_rgba8();
        let baseline: serde_json::Value =
            serde_json::from_slice(&std::fs::read(case.join("ocr-caption/first.json")).unwrap())
                .unwrap();
        let original: Vec<OcrLine> =
            serde_json::from_value(baseline["payload"]["lines"].clone()).unwrap();
        let actual = engine
            .recognize(&clean, &policy, &CancellationToken::default())
            .unwrap()
            .lines;
        assert_eq!(actual[0].text, original[0].text);
        assert!(actual[0].bounds.x >= 26 && actual[0].bounds.x <= 28);
        assert_eq!(
            actual[0].bounds.x as i64 + i64::from(actual[0].bounds.width),
            191
        );
        let actual_quad = actual[0].quad.unwrap().points;
        let original_quad = original[0].quad.unwrap().points;
        assert_eq!(actual_quad[1..3], original_quad[1..3]);
        assert_eq!(actual_quad[0].x, actual[0].bounds.x);
        assert_eq!(actual_quad[3].x, actual[0].bounds.x);
        assert_eq!(actual[1..], original[1..]);
    }
}
