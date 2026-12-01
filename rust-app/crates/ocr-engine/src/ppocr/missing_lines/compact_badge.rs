use image::{RgbImage, Rgba, RgbaImage};
use rust_protocol::OcrLanguagePolicy;

use super::{
    Area, CancellationToken, OcrDocument, OcrError, PpOcrAdapter, Proposal, difference, tiny_one,
};

struct Badge {
    patch: RgbaImage,
    local: Proposal,
    original: Area,
}

impl PpOcrAdapter {
    pub(super) fn recover_compact_badge(
        &self,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        document: &mut OcrDocument,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let (w, h) = rgb.dimensions();
        if !(48..=640).contains(&w)
            || !(24..=240).contains(&h)
            || u64::from(w) * u64::from(h) > 120_000
            || !(1..=8).contains(&document.lines.len())
        {
            return Ok(());
        }
        let claimed: Vec<_> = document
            .lines
            .iter()
            .map(|line| Area::rect(line.bounds))
            .collect();
        for badge in candidates(rgb, &claimed, cancellation)? {
            match self.confirm_tiny_one(&badge.patch, badge.local, policy, cancellation) {
                Ok(Some(mut line)) => {
                    let dx = badge.original.l as i32 - line.bounds.x;
                    let dy = badge.original.t as i32 - line.bounds.y;
                    line.bounds.x += dx;
                    line.bounds.y += dy;
                    if let Some(q) = &mut line.quad {
                        for p in &mut q.points {
                            p.x += dx;
                            p.y += dy;
                        }
                    }
                    document.lines.push(line);
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Ok(None) | Err(_) => {}
            }
        }
        Ok(())
    }
}

// Find small islands of flat fill independently of the card's surrounding
// gradient. The existing text boxes continue to own every pixel they cover.
fn candidates(
    rgb: &RgbImage,
    claimed: &[Area],
    cancel: &CancellationToken,
) -> Result<Vec<Badge>, OcrError> {
    let (w, h) = rgb.dimensions();
    let mut seen = vec![false; (w * h) as usize];
    let mut stack = Vec::new();
    let mut result = Vec::new();
    for seed in 0..w * h {
        if seed % 1024 == 0 && cancel.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        if seen[seed as usize] {
            continue;
        }
        let (x, y) = (seed % w, seed / w);
        let paper = rgb.get_pixel(x, y).0;
        let mut b = Area {
            l: x,
            t: y,
            r: x + 1,
            b: y + 1,
        };
        let mut pixels = 0;
        seen[seed as usize] = true;
        stack.push((x, y));
        while let Some((x, y)) = stack.pop() {
            pixels += 1;
            if pixels % 1024 == 0 && cancel.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            b.l = b.l.min(x);
            b.t = b.t.min(y);
            b.r = b.r.max(x + 1);
            b.b = b.b.max(y + 1);
            for (nx, ny) in [
                (x.saturating_sub(1), y),
                (x + 1, y),
                (x, y.saturating_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let i = (ny * w + nx) as usize;
                    if !seen[i] && rgb.get_pixel(nx, ny).0 == paper {
                        seen[i] = true;
                        stack.push((nx, ny));
                    }
                }
            }
        }
        if !(12..=32).contains(&b.width())
            || !(12..=32).contains(&b.height())
            || b.width().abs_diff(b.height()) > 5
            || pixels * 100 < b.width() * b.height() * 60
            || claimed.iter().any(|other| other.overlaps(b))
            || !has_outline(rgb, b, paper)
        {
            continue;
        }
        if let Some(badge) = measure_badge(rgb, b, paper) {
            result.push(badge);
            if result.len() == tiny_one::MAX_PROPOSALS {
                break;
            }
        }
    }
    Ok(result)
}

fn has_outline(rgb: &RgbImage, b: Area, paper: [u8; 3]) -> bool {
    // The rim and at least one exterior pixel must be visible on every side.
    // Prefer the farther sample when there is room for it.
    if b.l < 2 || b.t < 2 || b.r + 1 >= rgb.width() || b.b + 1 >= rgb.height() {
        return false;
    }
    let level = |p: [u8; 3]| p.into_iter().map(i32::from).sum::<i32>();
    let mut polarity = 0;
    for offset in [1, 2, 3] {
        let x = b.l + b.width() * offset / 4;
        let y = b.t + b.height() * offset / 4;
        for (edge, outer) in [
            ((b.l - 1, y), (b.l.saturating_sub(3), y)),
            ((b.r, y), ((b.r + 2).min(rgb.width() - 1), y)),
            ((x, b.t - 1), (x, b.t.saturating_sub(3))),
            ((x, b.b), (x, (b.b + 2).min(rgb.height() - 1))),
        ] {
            let rim = level(rgb[edge].0);
            let inside = level(paper) - rim;
            let outside = level(rgb[outer].0) - rim;
            if inside.abs() < 45
                || outside.abs() < 45
                || inside.signum() != outside.signum()
                || (polarity != 0 && inside.signum() != polarity)
            {
                return false;
            }
            polarity = inside.signum();
        }
    }
    true
}

fn measure_badge(rgb: &RgbImage, b: Area, paper: [u8; 3]) -> Option<Badge> {
    // Two pixels remove the rounded corners. The complete perimeter inside
    // that inset must still be paper: the crop cannot trim a wider symbol.
    let inside = Area {
        l: b.l + 2,
        t: b.t + 2,
        r: b.r - 2,
        b: b.b - 2,
    };
    let mut sample = RgbImage::from_pixel(112, 92, image::Rgb([255; 3]));
    let mut polarity = 0;
    let (left, top) = (40, 30);
    for y in inside.t..inside.b {
        for x in inside.l..inside.r {
            let pixel = rgb.get_pixel(x, y).0;
            let d = difference(&pixel, paper);
            if d < 8 {
                continue;
            }
            if x == inside.l || x + 1 == inside.r || y == inside.t || y + 1 == inside.b {
                return None;
            }
            let delta =
                std::array::from_fn::<_, 3, _>(|i| i16::from(pixel[i]) - i16::from(paper[i]));
            let low = *delta.iter().min()?;
            let high = *delta.iter().max()?;
            if high - low > 18
                || low.signum() != high.signum()
                || (polarity != 0 && polarity != low.signum())
            {
                return None;
            }
            polarity = low.signum();
            sample.put_pixel(
                left + x - inside.l,
                top + y - inside.t,
                image::Rgb([255 - d; 3]),
            );
        }
    }
    let search = Area {
        l: left,
        t: top,
        r: left + inside.width(),
        b: top + inside.height(),
    };
    let local = tiny_one::measure_candidate(&sample, search, [255; 3])?;
    let ink = local.ink;
    let original = Area {
        l: inside.l + (ink.l - left),
        t: inside.t + (ink.t - top),
        r: inside.l + (ink.r - left),
        b: inside.t + (ink.b - top),
    };
    let patch = RgbaImage::from_fn(sample.width(), sample.height(), |x, y| {
        let g = sample[(x, y)][0];
        Rgba([g, g, g, 255])
    });
    Some(Badge {
        patch,
        local,
        original,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn card(with_rim: bool, rows: &[&str]) -> RgbImage {
        let mut img = RgbImage::from_fn(160, 76, |_, y| Rgb([33 + y as u8 / 4, 40, 45]));
        for y in 38..57 {
            for x in 121..141 {
                let edge = x == 121 || x == 140 || y == 38 || y == 56;
                let color = if edge && with_rim {
                    [27, 27, 27]
                } else {
                    [70, 73, 73]
                };
                img.put_pixel(x, y, Rgb(color));
            }
        }
        for (dy, row) in rows.iter().enumerate() {
            for (dx, value) in row.bytes().enumerate() {
                if value == b'#' {
                    img.put_pixel(128 + dx as u32, 42 + dy as u32, Rgb([245; 3]));
                }
            }
        }
        img
    }

    const ONE: [&str; 11] = [
        "...#.", "#####", "#####", "#.###", "..###", "..###", "..###", "..###", "..###", "..###",
        "..###",
    ];

    #[test]
    fn local_counter_on_a_gradient_keeps_its_native_ink_and_existing_owner() {
        let image = card(true, &ONE);
        let candidates = candidates(&image, &[], &CancellationToken::new()).unwrap();
        assert_eq!(candidates.len(), 1);
        let ink = candidates[0].original;
        assert_eq!((ink.l, ink.t, ink.r, ink.b), (128, 42, 133, 53));
        assert!(
            super::candidates(&image, &[ink], &CancellationToken::new())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_empty_rim_bar_serif_and_unframed_stem_cannot_create_a_count() {
        let mut serif = ["..##."; 11];
        serif[0] = "#####";
        serif[10] = "#####";
        for img in [
            card(true, &[]),
            card(true, &["..##."; 11]),
            card(true, &serif),
            card(false, &ONE),
        ] {
            assert!(
                candidates(&img, &[], &CancellationToken::new())
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_single_visible_exterior_pixel_suffices_on_each_side_but_the_rim_alone_does_not() {
        let image = card(true, &ONE);
        for (x, y, w, h, eligible) in [
            (0, 0, 142, 76, true),
            (0, 0, 141, 76, false),
            (120, 0, 40, 76, true),
            (121, 0, 39, 76, false),
            (0, 0, 160, 58, true),
            (0, 0, 160, 57, false),
            (0, 37, 160, 39, true),
            (0, 38, 160, 38, false),
        ] {
            let crop = image::imageops::crop_imm(&image, x, y, w, h).to_image();
            assert_eq!(
                candidates(&crop, &[], &CancellationToken::new())
                    .unwrap()
                    .len(),
                usize::from(eligible)
            );
        }
    }
}
