use super::{
    Area, CancellationToken, OcrError, OcrLanguagePolicy, OcrLine, PpOcrAdapter, Proposal,
    Recovery, RgbImage, RgbaImage, covers_original_strokes, difference, match_line, measure_ink,
    page_paper,
};

struct Clipping {
    source: Proposal,
    left_cut: bool,
}

impl PpOcrAdapter {
    pub(super) fn check_native_clipped_lines(
        &self,
        image: &RgbaImage,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        lines: &mut [OcrLine],
        previous_len: usize,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let (w, h) = rgb.dimensions();
        if w.max(h) < 3200 || w.min(h) < 1440 || previous_len == 0 {
            return Ok(());
        }
        let Some(paper) = page_paper(rgb) else {
            return Ok(());
        };
        let mut candidates = Vec::new();
        for index in 0..previous_len {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            if let Some(cut) = clipping(rgb, paper, lines, index) {
                let ink = cut.source.ink;
                let extension = ink.r - Area::rect(lines[index].bounds).r;
                candidates.push((extension * 100 / ink.height(), index, cut));
            }
        }
        candidates.sort_by_key(|&(extent, index, _)| (std::cmp::Reverse(extent), index));
        for (_, index, cut) in candidates.into_iter().take(4) {
            let ink = cut.source.ink;
            let a = ink.padded(36, 20, w, h);
            let b = ink.padded(48, 24, w, h);
            if a == b || overlaps_neighbour(ink, lines, index) {
                continue;
            }
            let mut first: Option<OcrLine> = None;
            for window in [a, b] {
                if cancellation.is_cancelled() {
                    return Err(OcrError::Cancelled);
                }
                let local = match self.read_window(image, window, paper, 1, policy, cancellation) {
                    Ok(doc) => doc,
                    Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                    Err(_) => break,
                };
                let mut owned = local
                    .lines
                    .into_iter()
                    .filter_map(|l| match_line(l, window, ink));
                let Some(line) = owned.next() else { break };
                if owned.next().is_some()
                    || line.confidence_milli < 980
                    || overlaps_neighbour(Area::rect(line.bounds), lines, index)
                    || !covers_original_strokes(rgb, cut.source, &line, 100)
                    || !supported_completion(&lines[index].text, &line.text, cut.left_cut)
                {
                    break;
                }
                if let Some(previous) = first.take() {
                    if let Some(verified) = agreed_reading(previous, line) {
                        lines[index] = verified;
                    }
                } else {
                    first = Some(line);
                }
            }
        }
        Ok(())
    }
}

fn agreed_reading(first: OcrLine, second: OcrLine) -> Option<OcrLine> {
    if first.text != second.text {
        return None;
    }
    Some(if first.confidence_milli > second.confidence_milli {
        first
    } else {
        second
    })
}

fn overlaps_neighbour(area: Area, lines: &[OcrLine], index: usize) -> bool {
    lines
        .iter()
        .enumerate()
        .any(|(i, other)| i != index && area.overlaps(Area::rect(other.bounds)))
}

fn plain_words(text: &str) -> bool {
    let mut words = text.split(' ');
    let Some(first) = words.next() else {
        return false;
    };
    first.len() >= 2
        && first.as_bytes()[0].is_ascii_alphabetic()
        && first.as_bytes()[1..].iter().all(u8::is_ascii_lowercase)
        && text.contains(' ')
        && words.all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase()))
}

fn supported_completion(old: &str, new: &str, left_cut: bool) -> bool {
    if !plain_words(old) || !plain_words(new) || new.len() <= old.len() {
        return false;
    }
    // Only the first glyph can also change, and only if its own stroke crosses
    // the left edge. Everything already read between the two edges stays exact.
    if old.as_bytes()[1..] != new.as_bytes()[1..old.len()]
        || (old.as_bytes()[0] != new.as_bytes()[0]
            && !(left_cut
                && old.as_bytes()[0].is_ascii_uppercase()
                && new.as_bytes()[0].is_ascii_uppercase()
                && old.find(' ').unwrap_or(0) >= 4))
    {
        return false;
    }
    let suffix = &new[old.len()..];
    let letters = suffix.strip_prefix(' ').unwrap_or(suffix);
    (1..=8).contains(&letters.len()) && letters.bytes().all(|b| b.is_ascii_lowercase())
}

fn clipping(rgb: &RgbImage, paper: [u8; 3], lines: &[OcrLine], index: usize) -> Option<Clipping> {
    let line = &lines[index];
    let b = Area::rect(line.bounds);
    if line.ocr_readings_disagree
        || !plain_words(&line.text)
        || !(24..=240).contains(&b.width())
        || !(8..=20).contains(&b.height())
        || b.r > rgb.width()
        || b.b > rgb.height()
    {
        return None;
    }
    let [tl, tr, br, bl] = line.quad?.points;
    if [(tl.x, tl.y), (tr.x, tr.y), (br.x, br.y), (bl.x, bl.y)]
        != [
            (b.l as i32, b.t as i32),
            (b.r as i32, b.t as i32),
            (b.r as i32, b.b as i32),
            (b.l as i32, b.b as i32),
        ]
    {
        return None;
    }
    let measure = b.padded(28, 5, rgb.width(), rgb.height());
    if overlaps_neighbour(measure, lines, index) {
        return None;
    }
    let source = measure_ink(rgb, measure, paper, Recovery::Native)?;
    let ink = source.ink;
    let overhang = ink.r.saturating_sub(b.r);
    if !(4..=2 * ink.height() + 2).contains(&overhang)
        || b.l.abs_diff(ink.l) > 6
        || ink.l >= b.r
        || ink.t.abs_diff(b.t) > 6
        || ink.b.abs_diff(b.b) > 3
    {
        return None;
    }

    let marked = |x, y| difference(&rgb.get_pixel(x, y).0, paper) >= 8;
    // A separate label beyond a complete detection cannot create a crossing.
    // A diagonal stroke may continue a pixel above or below its starting row.
    let crosses = |edge| {
        edge > ink.l
            && edge < ink.r
            && (ink.t..ink.b).any(|y| {
                marked(edge - 1, y)
                    && (y.saturating_sub(1).max(ink.t)..=(y + 1).min(ink.b - 1))
                        .any(|yy| marked(edge, yy))
            })
    };
    if !crosses(b.r) {
        return None;
    }
    let mut gap = 0;
    let mut outside = 0;
    for x in ink.l..ink.r {
        let count = (ink.t..ink.b).filter(|&y| marked(x, y)).count();
        if count == 0 {
            gap += 1;
            if gap > ink.height().div_ceil(2) {
                return None;
            }
        } else {
            gap = 0;
        }
        if x >= b.r {
            outside += count;
        }
    }
    (outside >= 8).then(|| Clipping {
        source,
        left_cut: b.l.saturating_sub(ink.l) >= 2 && crosses(b.l),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use rust_protocol::{PhysicalPoint, PhysicalQuad, PhysicalRect};

    fn row(text: &str, b: Area) -> OcrLine {
        let p = |x, y| PhysicalPoint {
            x: x as i32,
            y: y as i32,
        };
        OcrLine {
            text: text.into(),
            quad: Some(PhysicalQuad {
                points: [p(b.l, b.t), p(b.r, b.t), p(b.r, b.b), p(b.l, b.b)],
            }),
            bounds: PhysicalRect {
                x: b.l as i32,
                y: b.t as i32,
                width: b.width(),
                height: b.height(),
            },
            confidence_milli: 990,
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn completion_only_changes_an_observed_cut_edge_of_plain_words() {
        assert!(supported_completion("Open the f", "Open the file", false));
        assert!(supported_completion("Open the", "Open the file", false));
        assert!(supported_completion("Dpen the fi", "Open the file", true));
        assert!(!supported_completion("Dpen the fi", "Open the file", false));
        for (old, new) in [
            ("Open six fi", "Open the file"),
            ("Open the file", "Open the file"),
            ("Open the fi", "Open the file now"),
            ("Open the f", "Open the files.json"),
            ("Open the V", "Open the Version"),
            ("Open the v1", "Open the v10"),
            ("Open the fi", "Open the fi/le"),
            ("Open two fi", "Open Two files"),
        ] {
            assert!(!supported_completion(old, new, true), "{old} -> {new}");
        }
    }

    #[test]
    fn only_matching_reads_return_their_own_native_geometry() {
        let a = Area {
            l: 32,
            t: 22,
            r: 82,
            b: 34,
        };
        let b = Area {
            l: 33,
            t: 23,
            r: 81,
            b: 34,
        };
        assert!(agreed_reading(row("Draw the file", a), row("Draw the files", b)).is_none());
        let mut second = row("Draw the file", b);
        second.confidence_milli = 999;
        let agreed = agreed_reading(row("Draw the file", a), second).unwrap();
        assert_eq!(Area::rect(agreed.bounds), b);
        assert_eq!(agreed.quad, row("Draw the file", b).quad);
    }

    #[test]
    fn pixels_must_cross_the_detection_and_belong_to_one_isolated_row() {
        let paper = [240; 3];
        let mut img = RgbImage::from_pixel(140, 70, Rgb(paper));
        // Synthetic vertical glyphs, with letter strokes cut by both boundaries.
        for x in (32..80).step_by(5) {
            for xx in x..x + 3 {
                for y in 25..33 {
                    img.put_pixel(xx, y, Rgb([210; 3]));
                }
            }
        }
        let b = Area {
            l: 34,
            t: 22,
            r: 69,
            b: 34,
        };
        let lines = [row("Draw the fi", b)];
        assert!(clipping(&img, paper, &lines, 0).unwrap().left_cut);
        let next = Area {
            l: 70,
            t: 22,
            r: 88,
            b: 35,
        };
        assert!(clipping(&img, paper, &[row("Draw the fi", b), row("Do it", next)], 0).is_none());
        for y in 25..33 {
            img.put_pixel(69, y, Rgb(paper));
        }
        assert!(clipping(&img, paper, &lines, 0).is_none());
    }
}
