use image::RgbaImage;
use rust_protocol::{OcrLine, PhysicalRect};

/// Propose a crop for an independent reread. The geometry alone never
/// supplies a digit or changes the OCR result.
pub(super) fn count_bounds(image: &RgbaImage, line: &OcrLine) -> Option<PhysicalRect> {
    reaction_areas(image, line.bounds, line.text.trim().strip_prefix('1')?)
        .map(|areas| areas.count_crop)
}

struct ReactionAreas {
    thumb_ink: PhysicalRect,
    count_crop: PhysicalRect,
}

fn reaction_areas(image: &RgbaImage, bounds: PhysicalRect, suffix: &str) -> Option<ReactionAreas> {
    if suffix.is_empty() || suffix.len() > 4 || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let PhysicalRect {
        x,
        y,
        width,
        height,
    } = bounds;
    if !(12..=48).contains(&height) || !(height..=height * 5).contains(&width) {
        return None;
    }
    let (x, y) = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
    if x.checked_add(width)? > image.width() || y.checked_add(height)? > image.height() {
        return None;
    }
    let paper = image.get_pixel(x, y).0;
    let mut columns = vec![0u64; width as usize];
    let mut peaks = vec![0u8; width as usize];
    for dy in 0..height {
        for dx in 0..width {
            let pixel = image.get_pixel(x + dx, y + dy).0;
            if pixel[3] != 255 {
                return None;
            }
            let contrast = distance(pixel, paper);
            peaks[dx as usize] = peaks[dx as usize].max(contrast);
            if contrast >= 56 {
                columns[dx as usize] |= 1u64 << dy;
            }
        }
    }
    let first = columns.iter().position(|&bits| bits != 0)?;
    let last = columns.iter().rposition(|&bits| bits != 0)?;
    let gap = (height as usize / 4).max(3);
    let space = first
        + columns[first..=last]
            .windows(gap)
            .position(|xs| xs.iter().all(|&x| x == 0))?;
    let number = space + columns[space..=last].iter().position(|&bits| bits != 0)?;
    let icon_peak = *peaks[first..space].iter().max()?;
    let number_peak = *peaks[number..=last].iter().max()?;
    if number_peak < 120 || number_peak.saturating_sub(icon_peak) < 32 {
        return None;
    }
    let (thumb_top, thumb_bottom) = thumb_ink_rows(&columns[first..space])?;
    if columns[number..=last]
        .windows(gap)
        .any(|xs| xs.iter().all(|&x| x == 0))
        || !has_button_outline(image, bounds, x + ((space + number) / 2) as u32, paper)
    {
        return None;
    }

    let rows = columns[number..=last]
        .iter()
        .fold(0u64, |bits, &col| bits | col);
    let top = rows.trailing_zeros();
    let bottom = 64 - rows.leading_zeros();
    let ink_height = bottom - top;
    let ink_width = (last + 1 - number) as u32;
    if ink_height < 5 || ink_width > ink_height * suffix.len() as u32 {
        return None;
    }
    // Leave plain padding for the recognizer, clipping it at the measured
    // gap so the thumb and the button frame cannot enter the crop.
    let pad = (ink_height / 2).clamp(2, 6);
    let left = (number as u32).saturating_sub(pad).max(space as u32);
    let right = (last as u32 + 1 + pad).min(width);
    let crop_top = top.saturating_sub(pad);
    let crop_bottom = (bottom + pad).min(height);
    Some(ReactionAreas {
        thumb_ink: PhysicalRect {
            x: (x + first as u32).try_into().ok()?,
            y: (y + thumb_top).try_into().ok()?,
            width: (space - first) as u32,
            height: thumb_bottom - thumb_top,
        },
        count_crop: PhysicalRect {
            x: (x + left).try_into().ok()?,
            y: (y + crop_top).try_into().ok()?,
            width: right - left,
            height: crop_bottom - crop_top,
        },
    })
}

/// A detector can emit individual rows for the thumb and its already readable
/// count. Drop only the low-confidence row whose pixels form the verified icon.
pub(super) fn suppress_separated_icons(image: &RgbaImage, lines: &mut Vec<OcrLine>) {
    let suppress = lines
        .windows(2)
        .map(|pair| separate_icon(image, &pair[0], &pair[1]))
        .collect::<Vec<_>>();
    let mut index = 0;
    lines.retain(|_| {
        let keep = !suppress.get(index).copied().unwrap_or(false);
        index += 1;
        keep
    });
}

fn separate_icon(image: &RgbaImage, icon: &OcrLine, count: &OcrLine) -> bool {
    if icon.confidence_milli > 550
        || icon.text.trim().chars().count() > 2
        || count.confidence_milli < 950
    {
        return false;
    }
    let left = icon.bounds;
    let right = count.bounds;
    let left_end = i64::from(left.x) + i64::from(left.width);
    let gap = i64::from(right.x) - left_end;
    let height = i64::from(left.height.max(right.height));
    if !(0..=height).contains(&gap) {
        return false;
    }
    let y = left.y.min(right.y);
    let left_bottom = i64::from(left.y) + i64::from(left.height);
    let right_bottom = i64::from(right.y) + i64::from(right.height);
    let overlap = left_bottom.min(right_bottom) - i64::from(left.y.max(right.y));
    if overlap * 3 < i64::from(left.height.min(right.height)) * 2 {
        return false;
    }
    // Individually detected boxes can end closer to the ink than the joined
    // box. Keep a two-pixel rim for the same four-sided outline check.
    const RIM: i32 = 2;
    let union_width = i64::from(right.x) + i64::from(right.width) - i64::from(left.x);
    let union_height = left_bottom.max(right_bottom) - i64::from(y);
    let (Some(x), Some(y), Ok(width), Ok(height)) = (
        left.x.checked_sub(RIM),
        y.checked_sub(RIM),
        u32::try_from(union_width + i64::from(2 * RIM)),
        u32::try_from(union_height + i64::from(2 * RIM)),
    ) else {
        return false;
    };
    let bounds = PhysicalRect {
        x,
        y,
        width,
        height,
    };
    reaction_areas(image, bounds, count.text.trim()).is_some_and(|areas| {
        let area = areas.count_crop;
        let center_x = i64::from(area.x) + i64::from(area.width / 2);
        let center_y = i64::from(area.y) + i64::from(area.height / 2);
        owns_thumb(left, areas.thumb_ink)
            && center_x >= i64::from(right.x)
            && center_x < i64::from(right.x) + i64::from(right.width)
            && center_y >= i64::from(right.y)
            && center_y < right_bottom
    })
}

fn owns_thumb(owner: PhysicalRect, ink: PhysicalRect) -> bool {
    let overlap = |start: i32, span: u32, ink_start: i32, ink_span: u32| {
        let (start, ink_start) = (i64::from(start), i64::from(ink_start));
        ((start + i64::from(span)).min(ink_start + i64::from(ink_span)) - start.max(ink_start))
            .max(0)
    };
    let width = overlap(owner.x, owner.width, ink.x, ink.width);
    let height = overlap(owner.y, owner.height, ink.y, ink.height);
    // A neighbouring text box may include a sliver of the thumb as padding.
    2 * width * height >= i64::from(ink.width) * i64::from(ink.height)
}

fn distance(a: [u8; 4], b: [u8; 4]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn thumb_ink_rows(columns: &[u64]) -> Option<(u32, u32)> {
    // Raised thumb, broad palm, separate rectangular cuff on the lower left.
    const SHAPE: [&[u8; 9]; 9] = [
        b".....#...",
        b"....##...",
        b"...###...",
        b"...#####.",
        b"##.######",
        b"##.######",
        b"##.######",
        b"##.######",
        b"##.#####.",
    ];
    let rows = columns.iter().fold(0u64, |bits, &col| bits | col);
    let top = rows.trailing_zeros() as usize;
    let height = 64 - rows.leading_zeros() as usize - top;
    let width = columns.len();
    if height < 8
        || width * 4 < height * 3
        || height * 4 < width * 3
        || !columns[1..width / 2].contains(&0)
    {
        return None;
    }
    let mut both = 0;
    let mut either = 0;
    for (x, &column) in columns.iter().enumerate() {
        for y in 0..height {
            let ink = column & (1u64 << (top + y)) != 0;
            let thumb =
                SHAPE[(2 * y + 1) * 9 / (2 * height)][(2 * x + 1) * 9 / (2 * width)] == b'#';
            both += usize::from(ink && thumb);
            either += usize::from(ink || thumb);
        }
    }
    (both * 100 >= either * 85).then_some((top as u32, (top + height) as u32))
}

fn has_button_outline(image: &RgbaImage, rect: PhysicalRect, gap_x: u32, paper: [u8; 4]) -> bool {
    let sample = |x: i64, y: i64| {
        let (x, y) = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
        image.get_pixel_checked(x, y).map(|pixel| pixel.0)
    };
    let ray = |x: i64, y: i64, dx: i64, dy: i64| {
        for i in 0..=i64::from(rect.height / 2) {
            let (x, y) = (x + dx * i, y + dy * i);
            let pixel = sample(x, y)?;
            if distance(pixel, paper) >= 22 {
                return Some((x, y, pixel));
            }
        }
        None
    };
    let (x, y) = (i64::from(rect.x), i64::from(rect.y));
    let center_y = y + i64::from(rect.height / 2);
    let gap_x = i64::from(gap_x);
    let (Some((left, _, border)), Some((right, _, r)), Some((_, top, t)), Some((_, bottom, b))) = (
        ray(x - 1, center_y, -1, 0),
        ray(x + i64::from(rect.width), center_y, 1, 0),
        ray(gap_x, y - 1, 0, -1),
        ray(gap_x, y + i64::from(rect.height), 0, 1),
    ) else {
        return false;
    };
    let near = |x, y, color| sample(x, y).is_some_and(|p| p[3] == 255 && distance(p, color) <= 14);
    if [r, t, b].iter().any(|&side| distance(side, border) > 14) {
        return false;
    }
    // Continuous rails around both objects, with the corner pixels outside
    // the rounded outline. A neighbouring divider does not enclose a button.
    for step in 1..=3 {
        let cx = left + (right - left) * step / 4;
        let cy = top + (bottom - top) * step / 4;
        if !near(cx, top, border)
            || !near(cx, bottom, border)
            || !near(left, cy, border)
            || !near(right, cy, border)
        {
            return false;
        }
    }
    let radius = ((bottom - top) / 4).clamp(2, 8);
    [
        (left, top, 1, 1),
        (right, top, -1, 1),
        (left, bottom, 1, -1),
        (right, bottom, -1, -1),
    ]
    .into_iter()
    .all(|(cx, cy, dx, dy)| {
        near(cx, cy, paper)
            && (1..=radius).any(|k| {
                near(cx + dx * k, cy + dy * k, border)
                    || near(cx + dx * (k + 1), cy + dy * k, border)
                    || near(cx + dx * k, cy + dy * (k + 1), border)
            })
    })
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};
    use rust_protocol::{OcrLine, PhysicalRect};

    const PAPER: Rgba<u8> = Rgba([255, 255, 255, 255]);
    const EDGE: Rgba<u8> = Rgba([205, 213, 223, 255]);
    const ICON: Rgba<u8> = Rgba([160, 160, 171, 255]);
    const INK: Rgba<u8> = Rgba([24, 24, 27, 255]);

    fn line(text: &str) -> OcrLine {
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x: 8,
                y: 8,
                width: 42,
                height: 24,
            },
            quad: None,
            confidence_milli: 730,
            ocr_readings_disagree: false,
        }
    }

    fn fixture() -> RgbaImage {
        let mut image = RgbaImage::from_pixel(72, 44, PAPER);
        for x in 8..53 {
            image.put_pixel(x, 4, EDGE);
            image.put_pixel(x, 35, EDGE);
        }
        for y in 9..31 {
            image.put_pixel(3, y, EDGE);
            image.put_pixel(56, y, EDGE);
        }
        for (dx, dy) in [(1, 4), (1, 3), (2, 2), (3, 1), (4, 1)] {
            for x in [3 + dx, 56 - dx] {
                for y in [4 + dy, 35 - dy] {
                    image.put_pixel(x, y, EDGE);
                }
            }
        }
        for (y, (left, right)) in [
            (8, 8),
            (7, 8),
            (6, 8),
            (5, 8),
            (4, 11),
            (4, 12),
            (4, 12),
            (4, 12),
            (4, 12),
            (4, 12),
            (4, 12),
            (4, 11),
            (4, 11),
        ]
        .into_iter()
        .enumerate()
        {
            for x in left..=right {
                image.put_pixel(13 + x, 15 + y as u32, ICON);
            }
            if y >= 6 {
                for x in 13..16 {
                    image.put_pixel(x, 15 + y as u32, ICON);
                }
            }
        }
        let digit = [
            "..####..", ".######.", ".##..##.", ".....##.", ".....##.", "....##..", "...##...",
            "..##....", ".###....", "########",
        ];
        for (y, row) in digit.iter().enumerate() {
            for (x, value) in row.bytes().enumerate() {
                if value == b'#' {
                    image.put_pixel(36 + x as u32, 15 + y as u32, INK);
                }
            }
        }
        image
    }

    #[test]
    fn proposes_only_the_count_in_an_outlined_thumb_button() {
        let image = fixture();
        let crop = super::count_bounds(&image, &line("12")).expect("reaction count");
        assert!(crop.x > 25 && crop.x <= 36 && crop.x + crop.width as i32 >= 44);
        assert!(crop.y <= 15 && crop.y + crop.height as i32 >= 25);
        assert_eq!(super::count_bounds(&image, &line("2")), None);
        assert_eq!(super::count_bounds(&image, &line("1")), None);
        assert_eq!(super::count_bounds(&image, &line("23")), None);
    }

    #[test]
    fn separate_icon_readings_are_removed_only_from_the_confirmed_reaction_button() {
        let image = fixture();
        for reading in ["7", "I7", "ь"] {
            let icon = OcrLine {
                bounds: PhysicalRect {
                    x: 9,
                    y: 10,
                    width: 19,
                    height: 21,
                },
                confidence_milli: 410,
                ..line(reading)
            };
            let count = OcrLine {
                bounds: PhysicalRect {
                    x: 34,
                    y: 10,
                    width: 14,
                    height: 21,
                },
                confidence_milli: 995,
                ..line("2")
            };
            let mut rows = vec![icon.clone(), count.clone()];
            super::suppress_separated_icons(&image, &mut rows);
            assert_eq!(rows, vec![count.clone()]);
            let mut unframed = image.clone();
            for pixel in unframed.pixels_mut() {
                if *pixel == EDGE {
                    *pixel = PAPER;
                }
            }
            let mut rows = vec![icon.clone(), count.clone()];
            super::suppress_separated_icons(&unframed, &mut rows);
            assert_eq!(rows, vec![icon.clone(), count.clone()]);

            let control = match reading {
                "7" => [
                    "########", "......##", ".....##.", "....##..", "...##...", "..##....",
                    ".##.....",
                ],
                "I7" => [
                    "#..#####", "#......#", "#.....#.", "#....#..", "#...#...", "#..#....",
                    "#.#.....",
                ],
                "ь" => [
                    "##......", "##......", "##......", "######..", "##....#.", "##....#.",
                    "######..",
                ],
                _ => unreachable!(),
            };
            let mut printed = image.clone();
            for y in 15..28 {
                for x in 13..26 {
                    printed.put_pixel(x, y, PAPER);
                }
            }
            for (y, glyph_row) in control.iter().enumerate() {
                for (x, pixel) in glyph_row.bytes().enumerate() {
                    if pixel == b'#' {
                        printed.put_pixel(15 + x as u32, 18 + y as u32, ICON);
                    }
                }
            }
            let mut rows = vec![icon.clone(), count.clone()];
            super::suppress_separated_icons(&printed, &mut rows);
            assert_eq!(rows, vec![icon, count]);
        }
    }

    #[test]
    fn keeps_visible_text_outside_the_thumb_even_if_its_box_touches_the_ink() {
        let mut image = fixture();
        for y in 16..24 {
            for x in 9..11 {
                image.put_pixel(x, y, Rgba([214, 214, 214, 255]));
            }
        }
        let count = OcrLine {
            bounds: PhysicalRect {
                x: 34,
                y: 10,
                width: 14,
                height: 21,
            },
            confidence_milli: 995,
            ..line("2")
        };
        let button = PhysicalRect {
            x: 6,
            y: 8,
            width: 44,
            height: 25,
        };
        let areas = super::reaction_areas(&image, button, "2").expect("visible reaction button");
        assert_eq!(
            areas.thumb_ink,
            PhysicalRect {
                x: 13,
                y: 15,
                width: 13,
                height: 13
            }
        );
        assert_eq!(
            areas.count_crop,
            PhysicalRect {
                x: 31,
                y: 10,
                width: 18,
                height: 20
            }
        );
        // The printed stroke is distinct from the real thumb starting at x=13.
        // The second box gets one column of thumb ink as detector padding.
        for width in [5, 6] {
            let text = OcrLine {
                bounds: PhysicalRect {
                    x: 8,
                    y: 10,
                    width,
                    height: 21,
                },
                confidence_milli: 410,
                ..line("I")
            };
            let mut rows = vec![text.clone(), count.clone()];
            super::suppress_separated_icons(&image, &mut rows);
            assert_eq!(rows, vec![text, count.clone()]);
        }
    }

    #[test]
    fn ordinary_digits_and_an_unframed_icon_keep_the_original_reading() {
        let mut unframed = fixture();
        for pixel in unframed.pixels_mut() {
            if *pixel == EDGE {
                *pixel = PAPER;
            }
        }
        assert_eq!(super::count_bounds(&unframed, &line("12")), None);

        let mut digits = fixture();
        for y in 15..28 {
            for x in 13..26 {
                digits.put_pixel(x, y, PAPER);
            }
            digits.put_pixel(20, y, ICON);
            digits.put_pixel(21, y, ICON);
        }
        digits.put_pixel(19, 16, ICON);
        digits.put_pixel(18, 17, ICON);
        assert_eq!(super::count_bounds(&digits, &line("12")), None);
    }
}
