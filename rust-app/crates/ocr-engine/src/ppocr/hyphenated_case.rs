use std::ops::Range;

use image::{RgbImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine};

use super::{
    CancellationToken, OcrError, PpOcrAdapter, emphatic_case::runs, is_latin_family,
    mixed_word_geometry::word_x_range, neighbour_ink::clean_word, preferred_model_families,
    words_with_spans,
};

impl PpOcrAdapter {
    pub(super) fn reread_hyphenated_case(
        &self,
        image: &RgbImage,
        policy: &OcrLanguagePolicy,
        lines: &mut [OcrLine],
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        if let OcrLanguagePolicy::Prefer(languages) = policy
            && !preferred_model_families(languages)
                .iter()
                .any(|(_, f)| is_latin_family(*f))
        {
            return Ok(());
        }
        let mut attempts = 0;
        for i in 1..lines.len() {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let row = &lines[i];
            if row.ocr_readings_disagree {
                continue;
            }
            let Some((pos, span)) = nomination(&row.text) else {
                continue;
            };
            let Some(word) = clean_word(image, &lines[i - 1], row, lines.get(i + 1), pos) else {
                continue;
            };
            let band = &word.projection;
            let Some(right) = word_x_range(band, row.text.split_whitespace().count(), pos + 1)
            else {
                continue;
            };
            let lower =
                imageops::crop_imm(band, right.start, 0, right.end - right.start, band.height());
            let token = &row.text[span.clone()];
            if !proves_cap_height(
                &word.clean,
                &lower.to_image(),
                token,
                word.clean_to_projection_y,
            ) {
                continue;
            }
            attempts += 1;
            let expected = token.to_ascii_uppercase();
            match self.verify_latin_token(&word.clean, &expected, cancellation) {
                Ok(Some(confidence)) => {
                    let row = &mut lines[i];
                    row.text.replace_range(span, &expected);
                    row.confidence_milli = row.confidence_milli.min(confidence);
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                _ => {}
            }
            if attempts == 2 {
                break;
            }
        }
        Ok(())
    }
}

fn nomination(text: &str) -> Option<(usize, Range<usize>)> {
    if !text.is_ascii()
        || text.contains(['/', '\\', '`', '"', '\'', '{', '}', '[', ']', '=', '<', '>'])
    {
        return None;
    }
    let words: Vec<_> = words_with_spans(text).collect();
    let mut candidates = words.iter().enumerate().filter(|(_, (_, word))| {
        let Some((left, right)) = word.split_once('-') else {
            return false;
        };
        let Some((before, after)) = left.split_once('s') else {
            return false;
        };
        (3..=6).contains(&left.len())
            && (1..=3).contains(&right.len())
            && !before.is_empty()
            && !after.is_empty()
            && before
                .bytes()
                .chain(after.bytes())
                .chain(right.bytes())
                .all(|b| b.is_ascii_uppercase())
    });
    let (pos, (span, _)) = candidates.next()?;
    if candidates.next().is_some() || pos == 0 {
        return None;
    }
    let next = words.get(pos + 1)?.1.as_bytes();
    // Two neighbouring lowercase bodies with no ascender or descender establish the local x-height.
    next.get(..2)?
        .iter()
        .all(|b| b"acemnorsuvwxz".contains(b))
        .then(|| (pos, span.clone()))
}

fn ink_extents(image: &RgbImage, level: u8) -> Vec<Range<u32>> {
    let paper = image.get_pixel(0, 0).0;
    let ink = |x, y| {
        image
            .get_pixel(x, y)
            .0
            .into_iter()
            .zip(paper)
            .any(|(a, b)| a.abs_diff(b) >= level)
    };
    runs(0..image.width(), |x| (0..image.height()).any(|y| ink(x, y)))
        .into_iter()
        .filter_map(|xs| {
            let mut rows = (0..image.height()).filter(|&y| xs.clone().any(|x| ink(x, y)));
            let top = rows.next()?;
            Some(top..rows.next_back().unwrap_or(top) + 1)
        })
        .collect()
}

fn proves_cap_height(code: &RgbImage, lower: &RgbImage, token: &str, y_offset: i32) -> bool {
    let Some(s) = token.find('s') else {
        return false;
    };
    [96, 140].into_iter().all(|level| {
        let capitals = ink_extents(code, level);
        let neighbours = ink_extents(lower, level);
        if capitals.len() != token.len() || neighbours.len() < 2 {
            return false;
        }
        let target = &capitals[s];
        let height = target.end - target.start;
        height >= 7
            && token.bytes().zip(&capitals).all(|(letter, bounds)| {
                if letter == b'-' {
                    bounds.end - bounds.start <= height / 3
                        && bounds.start > target.start
                        && bounds.end < target.end
                } else {
                    bounds.start.abs_diff(target.start) <= 1 && bounds.end.abs_diff(target.end) <= 1
                }
            })
            && neighbours[..2].iter().all(|bounds| {
                let x_height = bounds.end - bounds.start;
                x_height >= height.div_ceil(2)
                    && x_height + 2 <= height
                    && (target.end as i32 + y_offset).abs_diff(bounds.end as i32) <= 1
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn case_requires_cap_height_and_distinct_lowercase_on_the_same_baseline() {
        let paper = Rgb([255; 3]);
        let mut code = RgbImage::from_pixel(54, 16, paper);
        let paint = |im: &mut RgbImage, a, b, top, end, shade| {
            for y in top..end {
                for x in a..b {
                    im.put_pixel(x, y, Rgb([shade; 3]));
                }
            }
        };
        for (a, b, top, end) in [
            (3, 12, 2, 14),
            (15, 23, 2, 14),
            (25, 33, 2, 14),
            (36, 41, 7, 9),
            (43, 53, 2, 14),
        ] {
            paint(&mut code, a, b, top, end, 36);
        }
        let mut lower = RgbImage::from_pixel(24, 16, paper);
        paint(&mut lower, 2, 8, 5, 14, 42);
        paint(&mut lower, 10, 17, 5, 14, 42);
        assert!(proves_cap_height(&code, &lower, "UsB-C", 0));
        assert!(!proves_cap_height(&code, &lower, "UsB-C", 4));
        let mut small_caps = lower.clone();
        paint(&mut small_caps, 2, 8, 2, 5, 42);
        paint(&mut small_caps, 10, 17, 2, 5, 42);
        assert!(!proves_cap_height(&code, &small_caps, "UsB-C", 0));
        // The literal control replaces only S with a genuine s three pixels shorter.
        paint(&mut code, 15, 23, 2, 5, 255);
        assert!(!proves_cap_height(&code, &lower, "UsB-C", 0));
        // Faint ink from the previous row must not establish a capital.
        paint(&mut code, 15, 23, 2, 5, 150);
        assert!(!proves_cap_height(&code, &lower, "UsB-C", 0));
    }

    #[test]
    fn only_a_single_internal_s_of_a_standalone_hyphenated_code_is_nominated() {
        let source = "detachable UsB-C convenience.";
        let (position, span) = nomination(source).unwrap();
        assert_eq!((position, &source[span]), (1, "UsB-C"));
        assert!(nomination("connect XsQ-Z now").is_some());
        for text in [
            "connect USB-C now",
            "connect usb-c now",
            "connect Usb-C now",
            "connect UsB-c now",
            "connect Wi-Fi today",
            "open UsB-C.exe now",
            "open https://example/UsB-C now",
            r"open C:\My Files\UsB-C now",
            "open `UsB-C` now",
            "open UsB-C or XsQ-Z now",
            "open FooUsB-C now",
            "open UsB-C alone with no second \u{00e9}",
        ] {
            assert!(nomination(text).is_none(), "{text}");
        }
    }
}
