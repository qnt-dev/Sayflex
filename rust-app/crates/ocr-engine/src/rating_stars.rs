use image::RgbaImage;
use rust_protocol::OcrLine;

/// Require five matching icons in the source before omitting the OCR reading.
pub(super) fn is_five_icon_row(image: &RgbaImage, line: &OcrLine) -> bool {
    let text = line.text.trim();
    let hexagons = matches!(text, "•••••" | "00000");
    if !hexagons && (text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b == b'*')) {
        return false;
    }
    let bounds = line.bounds;
    let (Ok(x), Ok(y)) = (u32::try_from(bounds.x), u32::try_from(bounds.y)) else {
        return false;
    };
    let (width, height) = (bounds.width, bounds.height);
    if !(8..=64).contains(&height)
        || !(height * 3..=height * 9).contains(&width)
        || x.checked_add(width).is_none_or(|end| end > image.width())
        || y.checked_add(height).is_none_or(|end| end > image.height())
    {
        return false;
    }

    let background = image.get_pixel(x, y).0;
    if hexagons && (background[0] != background[1] || background[1] != background[2]) {
        return false;
    }
    let contrast = |pixel: [u8; 4]| {
        (0..3)
            .map(|i| pixel[i].abs_diff(background[i]))
            .max()
            .unwrap()
    };
    let right = x + width - 1;
    let bottom = y + height - 1;
    if [(x, y), (right, y), (right, bottom), (x, bottom)]
        .iter()
        .any(|&(cx, cy)| {
            let pixel = image.get_pixel(cx, cy).0;
            pixel[3] != 255 || contrast(pixel) > 12
        })
    {
        return false;
    }
    let mut columns = vec![0u64; width as usize];
    let mut hexagon_fill = None;
    for dy in 0..height {
        for dx in 0..width {
            let pixel = image.get_pixel(x + dx, y + dy).0;
            if pixel[3] != 255 {
                return false;
            }
            if hexagons {
                if pixel == background {
                    continue;
                }
                // The confirmed strip has one flat neutral fill, clear margins and low contrast.
                if !(8..=32).contains(&contrast(pixel))
                    || pixel[0] != pixel[1]
                    || pixel[1] != pixel[2]
                    || dx == 0
                    || dy == 0
                    || dx + 1 == width
                    || dy + 1 == height
                    || hexagon_fill.is_some_and(|fill| fill != pixel)
                {
                    return false;
                }
                hexagon_fill = Some(pixel);
            } else {
                if contrast(pixel) < 112 {
                    continue;
                }
                let [r, g, b, _] = pixel;
                if r.max(g).max(b) - r.min(g).min(b) < 64 {
                    return false;
                }
            }
            columns[dx as usize] |= 1u64 << dy;
        }
    }
    let starts = (0..columns.len())
        .filter(|&i| columns[i] != 0 && (i == 0 || columns[i - 1] == 0))
        .collect::<Vec<_>>();
    if starts.len() != 5 {
        return false;
    }
    let pitch = starts[1] - starts[0];
    let shape_at = |start: usize| columns[start..].split(|&bits| bits == 0).next().unwrap();
    let first = shape_at(starts[0]);
    let max_gap = if hexagons {
        first.len()
    } else {
        first.len() / 2
    };
    pitch - first.len() <= max_gap
        && starts
            .windows(2)
            .all(|pair| (pair[1] - pair[0]).abs_diff(pitch) <= 1)
        && starts[1..].iter().all(|&start| shape_at(start) == first)
        && if hexagons {
            is_solid_hexagon(first)
        } else {
            is_filled_star(first)
        }
}

fn is_solid_hexagon(columns: &[u64]) -> bool {
    let rows = columns.iter().fold(0u64, |rows, &column| rows | column);
    let top = rows.trailing_zeros();
    let bottom = 63 - rows.leading_zeros();
    let height = bottom - top + 1;
    let width = columns.len() as u32;
    if !(9..=32).contains(&width) || width > height || width * 4 < height * 3 {
        return false;
    }
    for tip in [top, bottom] {
        let bit = 1u64 << tip;
        if columns[columns.len() / 2] & bit == 0
            || columns.iter().filter(|&&column| column & bit != 0).count() as u32 > width / 8
        {
            return false;
        }
    }
    let last = width - 1;
    for (x, &column) in columns.iter().enumerate() {
        // No counter or gap, including a single background pixel inside a printed zero.
        let first_ink = column.trailing_zeros();
        let last_ink = 63 - column.leading_zeros();
        if column.count_ones() != last_ink - first_ink + 1 {
            return false;
        }
        let x = x as u32;
        let edge = if 2 * x < last {
            columns[0]
        } else {
            columns[last as usize]
        };
        let distance = (2 * x).abs_diff(last);
        for (depth, cap) in [
            (first_ink - top, edge.trailing_zeros() - top),
            (bottom - last_ink, bottom - (63 - edge.leading_zeros())),
        ] {
            // A flat vertical side joins two straight slopes ending at the central tips.
            if cap * 5 < height
                || cap * 5 > 2 * height
                || (depth * last).abs_diff(cap * distance) * 4 > last * 3
            {
                return false;
            }
        }
    }
    true
}

fn is_filled_star(columns: &[u64]) -> bool {
    // Five points, a filled centre and a notch between the two lower tips.
    const SILHOUETTE: [&[u8; 9]; 9] = [
        b"....#....",
        b"....#....",
        b"...###...",
        b"#########",
        b".#######.",
        b"..#####..",
        b"..#####..",
        b"..##.##..",
        b".##...##.",
    ];
    let rows = columns.iter().fold(0u64, |rows, &column| rows | column);
    let top = rows.trailing_zeros() as usize;
    let height = 64 - rows.leading_zeros() as usize - top;
    let width = columns.len();
    if height < 8 || width * 4 < height * 3 || height * 4 < width * 3 {
        return false;
    }
    let mut both = 0;
    let mut either = 0;
    for (x, &column) in columns.iter().enumerate() {
        for y in 0..height {
            let actual = column & (1u64 << (top + y)) != 0;
            let expected =
                SILHOUETTE[(2 * y + 1) * 9 / (2 * height)][(2 * x + 1) * 9 / (2 * width)] == b'#';
            both += usize::from(actual && expected);
            either += usize::from(actual || expected);
        }
    }
    both * 6 >= either * 5
}
