use std::ops::Range;

use image::{Rgb, RgbImage};

/// A word in visual left-to-right order within an already rectified line.
/// Every expected word boundary must have a distinct, visible gap in the ink.
pub(super) fn word_x_range(
    image: &RgbImage,
    word_count: usize,
    word_index: usize,
) -> Option<Range<u32>> {
    let (width, height) = image.dimensions();
    if width == 0 || height < 6 || word_index >= word_count || word_count > width as usize {
        return None;
    }

    let paper = image.get_pixel(0, 0);
    let contrast = |pixel: &Rgb<u8>| {
        (0..3)
            .map(|channel| paper[channel].abs_diff(pixel[channel]))
            .max()
            .unwrap_or(0)
    };
    // The projection assumes a flat background along both long edges.
    for y in [0, height - 1] {
        let edge_ink = (0..width)
            .filter(|&x| contrast(image.get_pixel(x, y)) > 20)
            .count();
        if edge_ink > width as usize / 8 {
            return None;
        }
    }

    let mut columns = vec![0u8; width as usize];
    let mut top = height;
    let mut bottom = 0;
    for (x, y, pixel) in image.enumerate_pixels() {
        let strength = contrast(pixel);
        let column = &mut columns[x as usize];
        *column = (*column).max(strength);
        if strength >= 64 {
            top = top.min(y);
            bottom = bottom.max(y + 1);
        }
    }
    let ink_height = bottom.saturating_sub(top);
    if ink_height < 5 {
        return None;
    }

    // A faint antialiased edge may move the cut by one pixel, but it must
    // not create/remove a word or expose a different gap inside a glyph.
    let soft = word_boundaries(&columns, 32, ink_height, word_count)?;
    let solid = word_boundaries(&columns, 64, ink_height, word_count)?;
    if soft.iter().zip(&solid).any(|(a, b)| a.abs_diff(*b) > 1) {
        return None;
    }
    Some(soft[word_index]..soft[word_index + 1])
}

fn word_boundaries(
    columns: &[u8],
    threshold: u8,
    ink_height: u32,
    word_count: usize,
) -> Option<Vec<u32>> {
    let mut ink = columns
        .iter()
        .enumerate()
        .filter_map(|(x, &strength)| (strength >= threshold).then_some(x as u32));
    let first = ink.next()?;
    let mut previous = first;
    let min_space = ink_height.div_ceil(4).max(3);
    let mut widest_inner_gap = 0;
    let mut narrowest_space = u32::MAX;
    let mut bounds = vec![first.saturating_sub(min_space)];
    for x in ink {
        let gap = x - previous - 1;
        if gap >= min_space {
            if gap > ink_height.saturating_mul(2) || bounds.len() == word_count {
                return None;
            }
            bounds.push(previous + 1 + gap / 2);
            narrowest_space = narrowest_space.min(gap);
        } else {
            widest_inner_gap = widest_inner_gap.max(gap);
        }
        previous = x;
    }
    // Near-equal word and letter gaps do not justify assigning pixels to a token.
    if bounds.len() != word_count || narrowest_space - widest_inner_gap < 2 {
        return None;
    }
    bounds.push(
        (previous + 1)
            .saturating_add(min_space)
            .min(columns.len() as u32),
    );
    Some(bounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed 3x5 masks so the geometry tests need no installed fonts. The
    // quote has a fully empty middle column even though it is one glyph.
    fn line(words: &[&str], dark: bool) -> RgbImage {
        let (paper, ink) = if dark { (20, 235) } else { (240, 25) };
        let mut image = RgbImage::from_pixel(160, 20, Rgb([paper; 3]));
        let mut x = 4;
        for word in words {
            for letter in word.bytes() {
                let mask = match letter {
                    b'Q' => [7, 5, 5, 7, 1],
                    b'7' => [7, 1, 2, 2, 2],
                    b'H' => [5, 5, 7, 5, 5],
                    b'2' => [7, 1, 7, 4, 7],
                    b'"' => [5, 5, 0, 0, 0],
                    _ => panic!("missing test glyph"),
                };
                for (y, bits) in mask.into_iter().enumerate() {
                    for dx in 0..3 {
                        if bits & (4 >> dx) != 0 {
                            for dy in 0..2 {
                                for sx in 0..2 {
                                    image.put_pixel(
                                        x + dx * 2 + sx,
                                        4 + y as u32 * 2 + dy,
                                        Rgb([ink; 3]),
                                    );
                                }
                            }
                        }
                    }
                }
                x += 8; // Six glyph pixels and two between letters.
            }
            x += 6; // Eight empty columns between words.
        }
        image
    }

    #[test]
    fn isolates_unequal_words_and_keeps_the_identifier_intact_on_both_backgrounds() {
        for dark in [false, true] {
            let image = line(&["H", "Q7H2\"", "27"], dark);
            assert_eq!(word_x_range(&image, 3, 0), Some(1..14));
            assert_eq!(word_x_range(&image, 3, 1), Some(14..60));
            assert_eq!(word_x_range(&image, 3, 2), Some(60..81));
        }
    }

    #[test]
    fn declines_an_unlisted_symbol_or_a_missing_word() {
        let image = line(&["H", "\"", "Q7", "27"], false);
        assert_eq!(word_x_range(&image, 3, 1), None);
        assert_eq!(word_x_range(&image, 5, 1), None);
        assert_eq!(word_x_range(&image, 4, 4), None);
    }

    #[test]
    fn declines_a_gap_that_exists_only_at_one_contrast_threshold() {
        let mut image = line(&["H", "Q7"], false);
        for x in 10..18 {
            image.put_pixel(x, 8, Rgb([192; 3]));
        }
        assert_eq!(word_x_range(&image, 2, 1), None);
    }

    #[test]
    fn declines_when_interword_and_letter_gaps_are_nearly_equal() {
        let mut image = line(&["H", "Q7"], false);
        // Shrink the eight-pixel space to three; the letter gap is two pixels.
        for x in 10..15 {
            image.put_pixel(x, 8, Rgb([25; 3]));
        }
        assert_eq!(word_x_range(&image, 2, 1), None);
    }
}
