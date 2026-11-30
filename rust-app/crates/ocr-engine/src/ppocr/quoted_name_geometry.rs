use std::ops::Range;

use image::RgbImage;

use super::mixed_word_geometry::word_x_range;

/// The byte span includes both ASCII double quotes. The returned horizontal
/// crop includes the actual quote marks and some surrounding paper.
pub(super) fn quoted_name_x_range(
    image: &RgbImage,
    line: &str,
    span: Range<usize>,
) -> Option<Range<u32>> {
    let quoted = line.get(span.clone())?;
    let name = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let before = line.get(..span.start)?;
    let after = line.get(span.end..)?;
    if name.is_empty()
        || name != name.trim()
        || name.contains('"')
        || before
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace())
        || after.chars().next().is_some_and(|c| !c.is_whitespace())
    {
        return None;
    }
    // Word indices below refer to left-to-right visual order.
    if !line.is_ascii()
        && unicode_bidi::BidiInfo::new(line, None)
            .levels
            .iter()
            .any(|level| level.is_rtl())
    {
        return None;
    }

    let count = line.split_whitespace().count();
    let first = before.split_whitespace().count();
    let last = first + quoted.split_whitespace().count() - 1;
    let mut crop = word_x_range(image, count, first)?;
    if last != first {
        crop.end = word_x_range(image, count, last)?.end;
    }
    for threshold in [32, 64] {
        if !has_both_quotes(image, crop.clone(), threshold) {
            return None;
        }
    }
    Some(crop)
}

struct Strip {
    x: Range<u32>,
    y: Range<u32>,
}

fn has_both_quotes(image: &RgbImage, crop: Range<u32>, threshold: u8) -> bool {
    let paper = image.get_pixel(0, 0);
    let mut strips = Vec::<Strip>::new();
    let mut top = image.height();
    let mut bottom = 0;
    for x in crop {
        let mut start = image.height();
        let mut end = 0;
        for y in 0..image.height() {
            let pixel = image.get_pixel(x, y);
            if (0..3).any(|i| paper[i].abs_diff(pixel[i]) >= threshold) {
                start = start.min(y);
                end = y + 1;
            }
        }
        if end == 0 {
            continue;
        }
        top = top.min(start);
        bottom = bottom.max(end);
        if let Some(last) = strips.last_mut().filter(|strip| strip.x.end == x) {
            last.x.end = x + 1;
            last.y.start = last.y.start.min(start);
            last.y.end = last.y.end.max(end);
        } else {
            strips.push(Strip {
                x: x..x + 1,
                y: start..end,
            });
        }
    }

    let [open_a, open_b, body @ .., close_a, close_b] = strips.as_slice() else {
        return false;
    };
    let h = bottom - top;
    let looks_like_quotes = |a: &Strip, b: &Strip| {
        let height = a.y.end - a.y.start;
        (2..=h.div_ceil(2)).contains(&height)
            && a.y.start.abs_diff(b.y.start) <= 1
            && a.y.end.abs_diff(b.y.end) <= 1
            && a.y.start.max(b.y.start) <= top + h.div_ceil(6)
            && a.x.end - a.x.start <= height.div_ceil(2)
            && b.x.end - b.x.start <= height.div_ceil(2)
            && b.x.start - a.x.end <= height.div_ceil(2)
    };
    looks_like_quotes(open_a, open_b)
        && looks_like_quotes(close_a, close_b)
        && body.iter().any(|strip| strip.y.end - strip.y.start > h / 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn line_image(left_quotes: bool, right_quotes: bool, dark: bool) -> RgbImage {
        let (paper, ink) = if dark { (20, 235) } else { (240, 25) };
        let mut image = RgbImage::from_pixel(136, 20, Rgb([paper; 3]));
        let mut mark = |x: Range<u32>, y: Range<u32>| {
            for x in x {
                for y in y.clone() {
                    image.put_pixel(x, y, Rgb([ink; 3]));
                }
            }
        };
        // Four words of unequal widths. Only the two middle ones form the name.
        for x in [4..18, 32..57, 65..98, 112..127] {
            mark(x, 4..14);
        }
        for x in [26..28, 29..31] {
            mark(x, if left_quotes { 4..8 } else { 4..14 });
        }
        for x in [99..101, 102..104] {
            mark(x, if right_quotes { 4..8 } else { 4..14 });
        }
        image
    }

    #[test]
    fn crops_both_printed_quotes_in_the_middle_of_a_line() {
        let text = "папка \"Q7iX KeyBoard.exe\" hoy";
        let start = text.find('"').unwrap();
        let end = text.rfind('"').unwrap() + 1;
        for dark in [false, true] {
            let image = line_image(true, true, dark);
            assert_eq!(quoted_name_x_range(&image, text, start..end), Some(22..108));
            assert_eq!(quoted_name_x_range(&image, text, start + 1..end), None);
        }
    }

    #[test]
    fn requires_two_short_strokes_at_both_edges_and_the_matching_word_count() {
        let text = "antes \"Mini Minl.exe\" hoy";
        let span = text.find('"').unwrap()..text.rfind('"').unwrap() + 1;
        for (left, right) in [(true, false), (false, true)] {
            let image = line_image(left, right, false);
            assert_eq!(quoted_name_x_range(&image, text, span.clone()), None);
        }
        let image = line_image(true, true, false);
        assert_eq!(
            quoted_name_x_range(&image, &format!("{text} más"), span),
            None
        );
    }
}
