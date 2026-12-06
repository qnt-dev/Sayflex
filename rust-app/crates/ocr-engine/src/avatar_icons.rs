use image::RgbaImage;
use rust_protocol::OcrLine;

const FACE: &[&[u8]] = &[
    b".....#####.....",
    b"...##.....##...",
    b"..#.........#..",
    b".#...##..##..#.",
    b".#...##..##..#.",
    b"#....#...#....#",
    b"#....#...#....#",
    b"#.............#",
    b"#..#.......#..#",
    b"#..#.......#..#",
    b".#..#.....#..#.",
    b".#...#####...#.",
    b"..#.........#..",
    b"...##.....##...",
    b".....#####.....",
];

const PENCIL: &[&[u8]] = &[
    b".........##..",
    b"........#..#.",
    b".......#....#",
    b"......######.",
    b".....#...##..",
    b"....#...##...",
    b"...#...##....",
    b"..#...##.....",
    b".#...##......",
    b".#..##.......",
    b"#..##........",
    b"####.........",
    b"##...........",
];

// The silhouette is tested only inside a verified circular avatar next to a
// name and dated byline. Both occupied and missing strokes count in the fit.
struct Glyph {
    x: i32,
    y: i32,
    radius: i32,
    ink: Vec<(i32, i32)>,
}

pub(super) fn omit_picture_fragments(image: &RgbaImage, lines: &mut Vec<OcrLine>) {
    let mut omit = vec![false; lines.len()];
    for (index, line) in lines
        .iter()
        .enumerate()
        .filter(|(_, line)| possible_fragment(line))
    {
        let (cx, cy) = center(line);
        let Some(scale) = byline_scale(lines, cx, cy) else {
            continue;
        };
        let Some(glyph) = avatar_glyph(image, cx, cy, scale) else {
            continue;
        };
        if glyph.matches(FACE)
            && line.bounds.width <= glyph.radius as u32
            && line.bounds.height <= glyph.radius as u32
        {
            omit[index] = true;
        } else if line.quad.is_some_and(|q| {
            let a = q.points[0];
            let b = q.points[1];
            b.x.abs_diff(a.x) >= 3 && (b.x.abs_diff(a.x)).abs_diff(b.y.abs_diff(a.y)) <= 3
        }) && glyph.matches(PENCIL)
        {
            for (i, badge) in lines
                .iter()
                .enumerate()
                .filter(|(_, l)| possible_fragment(l))
            {
                if striped_badge(image, &glyph, badge) {
                    omit[index] = true;
                    omit[i] = true;
                }
            }
        }
    }
    let mut flags = omit.into_iter();
    lines.retain(|_| !flags.next().unwrap());
}

fn possible_fragment(line: &OcrLine) -> bool {
    let text = line.text.trim();
    line.confidence_milli <= 650
        && (1..=2).contains(&text.chars().count())
        && text.chars().all(char::is_alphabetic)
        && line.bounds.width <= 96
        && line.bounds.height <= 96
}

fn center(line: &OcrLine) -> (i32, i32) {
    let b = line.bounds;
    (
        b.x.saturating_add((b.width / 2) as i32),
        b.y.saturating_add((b.height / 2) as i32),
    )
}

fn byline_scale(lines: &[OcrLine], cx: i32, cy: i32) -> Option<i32> {
    for title in lines {
        let b = title.bounds;
        if !(12..=64).contains(&b.height) {
            continue;
        }
        let h = b.height as i32;
        let dx = i64::from(b.x) - i64::from(cx);
        let dy = i64::from(cy) - i64::from(center(title).1);
        if !(i64::from(h / 2)..=i64::from(h * 2)).contains(&dx)
            || !(1..=i64::from(h)).contains(&dy)
            || title
                .text
                .chars()
                .filter(|c| c.is_alphabetic())
                .take(3)
                .count()
                < 3
        {
            continue;
        }
        if let Some(date) = lines.iter().find(|date| {
            let d = date.bounds;
            let lower = i64::from(center(date).1) - i64::from(cy);
            (1..=i64::from(h + h / 2)).contains(&lower)
                && d.x.abs_diff(b.x) <= b.height / 2
                && (b.height / 2..=2 * b.height).contains(&d.height)
                && is_byline_date(&date.text)
        }) {
            return Some((h + date.bounds.height as i32) / 2);
        }
    }
    None
}

fn is_byline_date(text: &str) -> bool {
    let text = text.trim();
    let mut parts = text.split_whitespace();
    if let (Some(first), Some(second), Some(year), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        return named_month(second).is_some_and(|month| valid_date(first, month, year))
            || named_month(first).is_some_and(|month| {
                valid_date(second.strip_suffix(',').unwrap_or(second), month, year)
            });
    }

    if text.len() != 10 || !text.is_ascii() {
        return false;
    }
    let bytes = text.as_bytes();
    let numeric_date =
        |day, month, year| date_number(month).is_some_and(|month| valid_date(day, month, year));
    if bytes[4] == b'-' && bytes[7] == b'-' {
        return numeric_date(&text[8..], &text[5..7], &text[..4]);
    }
    if !matches!(bytes[2], b'.' | b'/') || bytes[2] != bytes[5] {
        return false;
    }
    let (first, second, year) = (&text[..2], &text[3..5], &text[6..]);
    numeric_date(first, second, year) || bytes[2] == b'/' && numeric_date(second, first, year)
}

fn named_month(word: &str) -> Option<u16> {
    // Named dates in the review bylines use English or Russian month names.
    const MONTHS: [(&str, &str); 12] = [
        ("january", "января"),
        ("february", "февраля"),
        ("march", "марта"),
        ("april", "апреля"),
        ("may", "мая"),
        ("june", "июня"),
        ("july", "июля"),
        ("august", "августа"),
        ("september", "сентября"),
        ("october", "октября"),
        ("november", "ноября"),
        ("december", "декабря"),
    ];
    let word = word.to_lowercase();
    (1..=12)
        .zip(MONTHS)
        .find_map(|(month, (english, russian))| {
            (word == english || word == russian).then_some(month)
        })
}

fn date_number(text: &str) -> Option<u16> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn valid_date(day: &str, month: u16, year: &str) -> bool {
    if !(1..=2).contains(&day.len()) || year.len() != 4 {
        return false;
    }
    let (Some(day), Some(year)) = (date_number(day), date_number(year)) else {
        return false;
    };
    if year == 0 {
        return false;
    }
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || year.is_multiple_of(4) && !year.is_multiple_of(100) => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

fn difference(a: [u8; 4], b: [u8; 4]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn chroma([r, g, b, _]: [u8; 4]) -> u8 {
    r.max(g).max(b) - r.min(g).min(b)
}

fn avatar_glyph(image: &RgbaImage, cx: i32, cy: i32, scale: i32) -> Option<Glyph> {
    let reach = scale * 3 / 2;
    if cx < reach
        || cy < reach
        || i64::from(cx) + i64::from(reach) >= i64::from(image.width())
        || i64::from(cy) + i64::from(reach) >= i64::from(image.height())
    {
        return None;
    }
    let pixel = |x: i32, y: i32| image.get_pixel(x as u32, y as u32).0;
    let start = 3 * scale / 5;
    let paper = pixel(cx - start, cy);
    if paper[3] != 255 || chroma(paper) > 20 {
        return None;
    }
    let contrast = |x, y| difference(pixel(x, y), paper);
    let mut radii = [0; 4];
    for (slot, (dx, dy)) in radii.iter_mut().zip([(0, -1), (-1, 0), (1, 0), (0, 1)]) {
        *slot = (start..=reach).find(|i| contrast(cx + i * dx, cy + i * dy) >= 14)?;
    }
    radii.sort_unstable();
    let radius = (radii[1] + radii[2]) / 2;
    if radii[3] - radii[0] > radius / 3 {
        return None;
    }
    // The lower-right rim is allowed to be covered by a badge.
    for (dx, dy) in [(-1, -1), (1, -1), (-1, 1)] {
        if !(3 * radius / 5..=4 * radius / 5 + 1).any(|k| contrast(cx + k * dx, cy + k * dy) >= 8) {
            return None;
        }
    }
    let half = 3 * radius / 5;
    let mut pixels = Vec::new();
    let mut peak = 0;
    for y in cy - half..=cy + half {
        for x in cx - half..=cx + half {
            let value = pixel(x, y);
            if value[3] != 255 || chroma(value) > 32 {
                return None;
            }
            let strength = difference(value, paper);
            peak = peak.max(strength);
            if strength >= 20 {
                pixels.push(((x, y), strength));
            }
        }
    }
    if peak < 28 {
        return None;
    }
    let threshold = (u16::from(peak) * 2 / 3).clamp(20, 32) as u8;
    let ink = pixels
        .into_iter()
        .filter_map(|(point, c)| (c >= threshold).then_some(point))
        .collect();
    Some(Glyph {
        x: cx,
        y: cy,
        radius,
        ink,
    })
}

impl Glyph {
    fn matches(&self, model: &[&[u8]]) -> bool {
        let Some(x0) = self.ink.iter().map(|p| p.0).min() else {
            return false;
        };
        let x1 = self.ink.iter().map(|p| p.0).max().unwrap();
        let y0 = self.ink.iter().map(|p| p.1).min().unwrap();
        let y1 = self.ink.iter().map(|p| p.1).max().unwrap();
        let (w, h) = (x1 - x0, y1 - y0);
        if w < 7
            || h < 7
            || w.abs_diff(h) > (w.max(h) / 5) as u32
            || ((x0 - self.x) + (x1 - self.x)).abs() > self.radius / 2
            || ((y0 - self.y) + (y1 - self.y)).abs() > self.radius / 2
        {
            return false;
        }
        let size = model.len();
        let mut mask = vec![vec![b'.'; size]; size];
        let scale = |delta, extent| ((delta * (size as i32 - 1) + extent / 2) / extent) as usize;
        for &(x, y) in &self.ink {
            mask[scale(y - y0, h)][scale(x - x0, w)] = b'#';
        }
        let seen: Vec<&[u8]> = mask.iter().map(Vec::as_slice).collect();
        // One grid cell allows antialiasing, not the loss of eyes or a mouth.
        covers(model, &seen) && covers(&seen, model)
    }
}

fn covers(source: &[&[u8]], target: &[&[u8]]) -> bool {
    let mut total = 0;
    let mut hits = 0;
    for (y, row) in source.iter().enumerate() {
        for x in (0..row.len()).filter(|&x| row[x] == b'#') {
            total += 1;
            if (y.saturating_sub(1)..=(y + 1).min(target.len() - 1)).any(|j| {
                target[j][x.saturating_sub(1)..=(x + 1).min(row.len() - 1)].contains(&b'#')
            }) {
                hits += 1;
            }
        }
    }
    hits * 100 >= 97 * total
}

fn striped_badge(image: &RgbaImage, disk: &Glyph, line: &OcrLine) -> bool {
    let r = disk.radius;
    let (cx, cy) = center(line);
    let b = line.bounds;
    if !(r / 2..=r + 2).contains(&cx.saturating_sub(disk.x))
        || !(r / 2..=r + 2).contains(&cy.saturating_sub(disk.y))
        || b.width > 2 * r as u32
        || b.height > 2 * r as u32
    {
        return false;
    }
    let (Ok(x), Ok(y)) = (u32::try_from(b.x), u32::try_from(b.y)) else {
        return false;
    };
    if x.saturating_add(b.width) > image.width() || y.saturating_add(b.height) > image.height() {
        return false;
    }
    let mut rows = Vec::new();
    for yy in y..y + b.height {
        let mut ink = (x..x + b.width).filter(|&xx| chroma(image.get_pixel(xx, yy).0) >= 85);
        if let Some(left) = ink.next() {
            let right = ink.next_back().unwrap_or(left);
            if (left..=right).any(|xx| chroma(image.get_pixel(xx, yy).0) < 85) {
                return false;
            }
            rows.push((yy, left, right));
        }
    }
    let h = rows.len();
    if h < 6 || rows[h - 1].0 - rows[0].0 + 1 != h as u32 {
        return false;
    }
    let width = |i: usize| rows[i].2 - rows[i].1 + 1;
    let center = width(h / 2);
    if center.abs_diff(h as u32) > 2
        || center as i32 > r
        || (center as i32) < r / 3
        || width(0) * 3 > center * 2
        || width(h - 1) * 3 > center * 2
    {
        return false;
    }
    for i in 0..h / 2 {
        if width(i) > width(i + 1)
            || width(h - 1 - i) > width(h - 2 - i)
            || width(i).abs_diff(width(h - 1 - i)) > 1
            || (rows[i].1 + rows[i].2).abs_diff(rows[h / 2].1 + rows[h / 2].2) > 2
        {
            return false;
        }
    }
    let color = |i: usize| {
        let (yy, l, r) = rows[i];
        image.get_pixel(l + 3 * (r - l) / 4, yy).0
    };
    let top = color(h / 5);
    let middle = color(h / 2);
    let bottom = color(h - 1 - h / 5);
    difference(top, bottom) <= 24 && difference(top, middle) >= 70
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use rust_protocol::{PhysicalPoint, PhysicalQuad, PhysicalRect};

    const SMILE: &[&[u8]] = &[
        b".....#####.....",
        b"...##.....##...",
        b"..#.........#..",
        b".#...........#.",
        b".#...#...#...#.",
        b"#....#...#....#",
        b"#....#...#....#",
        b"#.............#",
        b"#.............#",
        b"#..#.......#..#",
        b".#..#.....#..#.",
        b".#...#####...#.",
        b"..#.........#..",
        b"...##.....##...",
        b".....#####.....",
    ];
    const OUTLINED_PEN: &[&[u8]] = &[
        b"..........#..",
        b".........#.#.",
        b"........#...#",
        b"......######.",
        b"......#...#..",
        b"......#..#...",
        b".....#..#....",
        b"....#..#.....",
        b"...#..#......",
        b"..#..#.......",
        b".#..#........",
        b".###.........",
        b"##...........",
    ];
    const INITIALS: &[&[u8]] = &[
        b"####..#####",
        b"#...#.#....",
        b"#...#.#....",
        b"####..####.",
        b"#.....#....",
        b"#.....#....",
        b"#.....#####",
    ];
    const O: &[&[u8]] = &[
        b"...#####...",
        b"..#.....#..",
        b".#.......#.",
        b"#.........#",
        b"#.........#",
        b"#.........#",
        b"#.........#",
        b"#.........#",
        b".#.......#.",
        b"..#.....#..",
        b"...#####...",
    ];

    fn line(text: &str, x: i32, y: i32, width: u32, height: u32) -> OcrLine {
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x,
                y,
                width,
                height,
            },
            quad: None,
            confidence_milli: 500,
            ocr_readings_disagree: false,
        }
    }

    fn sample(drawing: &[&[u8]], badge: bool) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(220, 100, Rgba([250, 250, 250, 255]));
        for y in 24i32..69 {
            for x in 24i32..69 {
                let d = (x - 46).pow(2) + (y - 46).pow(2);
                if d <= 21 * 21 {
                    let v = if d >= 19 * 19 { 155 } else { 235 };
                    image.put_pixel(x as u32, y as u32, Rgba([v, v, v, 255]));
                }
            }
        }
        for (y, row) in drawing.iter().enumerate() {
            for (x, &px) in row.iter().enumerate() {
                if px == b'#' {
                    image.put_pixel(
                        46 + x as u32 - row.len() as u32 / 2,
                        46 + y as u32 - drawing.len() as u32 / 2,
                        Rgba([100, 100, 100, 255]),
                    );
                }
            }
        }
        if badge {
            for (y, width) in [4, 6, 8, 10, 10, 10, 10, 8, 6, 4].into_iter().enumerate() {
                let color = if (3..7).contains(&y) {
                    [245, 215, 45, 255]
                } else {
                    [200, 20, 50, 255]
                };
                for x in 62 - width / 2..62 + width / 2 {
                    image.put_pixel(x, 57 + y as u32, Rgba(color));
                }
            }
        }
        image
    }

    fn byline() -> Vec<OcrLine> {
        vec![
            line("Taylor B.", 72, 29, 75, 20),
            line("25 June 2025", 71, 48, 100, 20),
        ]
    }

    fn pen_lines() -> Vec<OcrLine> {
        let mut lines = byline();
        let mut pen = line("о", 33, 33, 26, 26);
        pen.quad = Some(PhysicalQuad {
            points: [(33, 46), (46, 33), (59, 46), (46, 59)].map(|(x, y)| PhysicalPoint { x, y }),
        });
        lines.push(pen);
        lines.push(line("O", 56, 56, 13, 13));
        lines
    }

    #[test]
    fn verified_smiling_face_is_omitted_only_next_to_the_byline() {
        let image = sample(SMILE, false);
        let face = line("PE", 42, 43, 9, 7);
        let mut nearby = byline();
        nearby.push(face.clone());
        omit_picture_fragments(&image, &mut nearby);
        assert_eq!(nearby, byline());
        let mut alone = vec![face.clone()];
        omit_picture_fragments(&image, &mut alone);
        assert_eq!(alone, [face]);
    }

    #[test]
    fn avatar_suppression_requires_a_full_date_beside_the_name() {
        let image = sample(SMILE, false);
        let face = line("PE", 42, 43, 9, 7);
        for date in [
            "25 June 2025",
            "25 февраля 2025",
            "12 марта 2025",
            "February 29, 2024",
            "29.02.2024",
            "2024-02-29",
            "02/29/2024",
        ] {
            let mut lines = byline();
            lines[1].text = date.to_owned();
            let expected = lines.clone();
            lines.push(face.clone());
            omit_picture_fragments(&image, &mut lines);
            assert_eq!(lines, expected, "{date}");
        }
        for date in [
            "Version 1.2.3.4",
            "Order 87319",
            "ID 2025",
            "25 reviews 2025",
            "2025-02-29",
            "2025-02/01",
            "1.2.2025",
            "25 June 20250",
        ] {
            let mut lines = byline();
            lines[1].text = date.to_owned();
            lines.push(face.clone());
            let expected = lines.clone();
            omit_picture_fragments(&image, &mut lines);
            assert_eq!(lines, expected, "{date}");
        }
    }

    #[test]
    fn verified_pencil_and_striped_badge_are_only_omitted_together() {
        let mut lines = pen_lines();
        omit_picture_fragments(&sample(OUTLINED_PEN, true), &mut lines);
        assert_eq!(lines, byline());
        let mut lines = pen_lines();
        omit_picture_fragments(&sample(OUTLINED_PEN, false), &mut lines);
        assert_eq!(lines, pen_lines());
    }

    #[test]
    fn real_initials_letters_numbers_and_punctuation_survive_inside_the_same_disk() {
        for drawing in [INITIALS, O] {
            let image = sample(drawing, true);
            let mut lines = pen_lines();
            for word in ["PE", "O", "0", "1", "2", "…", "."] {
                lines.push(line(word, 42, 43, 9, 7));
            }
            let expected = lines.clone();
            omit_picture_fragments(&image, &mut lines);
            assert_eq!(lines, expected);
        }
    }
}
