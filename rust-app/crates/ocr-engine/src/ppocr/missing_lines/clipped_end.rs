use super::{
    Area, CancellationToken, OcrError, OcrLanguagePolicy, OcrLine, PpOcrAdapter, Proposal,
    Recovery, RgbImage, RgbaImage, covers_original_strokes, difference, match_line, measure_ink,
    page_paper,
};

impl PpOcrAdapter {
    pub(super) fn check_one_clipped_end(
        &self,
        image: &RgbaImage,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        lines: &mut [OcrLine],
        previous_len: usize,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let Some(paper) = page_paper(rgb) else {
            return Ok(());
        };
        for index in 0..previous_len {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let original = &lines[index];
            let bounds = Area::rect(original.bounds);
            let Some(measure) = measurement_area(original, rgb.width(), rgb.height()) else {
                continue;
            };
            if overlaps_other(measure, index, lines) {
                continue;
            }
            let Some(proposal) = measure_ink(rgb, measure, paper, Recovery::Faint) else {
                continue;
            };
            let Some(dot) = clipped_stroke(rgb, proposal, bounds) else {
                continue;
            };
            let mut alternatives = Vec::with_capacity(2);
            for (pad_x, pad_y, gain) in [(36, 20, 5), (48, 24, 7)] {
                if cancellation.is_cancelled() {
                    return Err(OcrError::Cancelled);
                }
                let area = proposal.ink.padded(pad_x, pad_y, rgb.width(), rgb.height());
                let doc = match self.read_window(image, area, paper, gain, policy, cancellation) {
                    Ok(doc) => doc,
                    Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                    Err(_) => continue,
                };
                let mut owned = doc
                    .lines
                    .into_iter()
                    .filter_map(|line| match_line(line, area, proposal.ink));
                let Some(candidate) = owned.next() else {
                    continue;
                };
                if owned.next().is_some()
                    || candidate.confidence_milli < 980
                    || overlaps_other(Area::rect(candidate.bounds), index, lines)
                    || !terminal_edit(&original.text, &candidate.text, dot)
                {
                    continue;
                }
                let tail = Proposal {
                    ink: Area {
                        l: bounds.r,
                        ..proposal.ink
                    },
                    ..proposal
                };
                if covers_original_strokes(rgb, proposal, &candidate, 95)
                    && covers_original_strokes(rgb, tail, &candidate, 100)
                {
                    alternatives.push(candidate);
                }
            }
            apply_evidence(&mut lines[index], alternatives);
            break;
        }
        Ok(())
    }
}

fn overlaps_other(area: Area, index: usize, lines: &[OcrLine]) -> bool {
    lines
        .iter()
        .enumerate()
        .any(|(i, line)| i != index && area.overlaps(Area::rect(line.bounds)))
}

fn plain_ending(text: &str) -> Option<(&str, &str)> {
    let (prefix, word) = text.rsplit_once(' ')?;
    if !(4..=32).contains(&word.len())
        || !word.bytes().all(|b| b.is_ascii_lowercase())
        || prefix.split_whitespace().nth(1).is_none()
        || !prefix
            .split_whitespace()
            .all(|s| s.bytes().all(|b| b.is_ascii_alphabetic()))
    {
        return None;
    }
    Some((prefix, word))
}

fn measurement_area(line: &OcrLine, width: u32, height: u32) -> Option<Area> {
    plain_ending(&line.text)?;
    let b = Area::rect(line.bounds);
    if !(40..=320).contains(&b.width()) || !(8..=28).contains(&b.height()) {
        return None;
    }
    let [a, tr, br, bl] = line.quad?.points;
    // A right-hand truncation has an unambiguous pixel boundary only for
    // upright left-to-right detections with this exact reading edge.
    if !line.text.is_ascii()
        || a.x >= tr.x
        || a.y != tr.y
        || br.y != bl.y
        || a.x != bl.x
        || tr.x != br.x
        || tr.x != b.r as i32
    {
        return None;
    }
    Some(b.padded(12, 4, width, height))
}

fn terminal_edit(original: &str, candidate: &str, has_dot: bool) -> bool {
    let Some((prefix, old)) = plain_ending(original) else {
        return false;
    };
    let body = if has_dot {
        let Some(body) = candidate.strip_suffix('.') else {
            return false;
        };
        body
    } else {
        candidate
    };
    let Some((new_prefix, new)) = plain_ending(body) else {
        return false;
    };
    prefix == new_prefix
        && old.len() == new.len()
        && old != new
        && old[..old.len() - 1] == new[..new.len() - 1]
}

// Only a connected piece of the last glyph can nominate a word correction.
// A detached dot by itself, a button, or unrelated ink below the baseline cannot.
fn clipped_stroke(image: &RgbImage, proposal: Proposal, bounds: Area) -> Option<bool> {
    let ink = proposal.ink;
    let edge = bounds.r;
    if !(8..=32).contains(&proposal.peak)
        || ink.l.abs_diff(bounds.l) > 8
        || ink.t < bounds.t
        || ink.b > bounds.b
        || !(2..=10).contains(&ink.r.saturating_sub(edge))
        || edge <= ink.l
    {
        return None;
    }
    let start = edge - 1;
    let width = (ink.r - start) as usize;
    let mut visited = vec![false; width * ink.height() as usize];
    let offset = |x: u32, y: u32| (y - ink.t) as usize * width + (x - start) as usize;
    let marked = |x, y| difference(&image.get_pixel(x, y).0, proposal.paper) >= 8;
    for y in ink.t..ink.b {
        if !marked(start, y) || visited[offset(start, y)] {
            continue;
        }
        visited[offset(start, y)] = true;
        let mut stack = vec![(start, y)];
        let (mut far, mut top, mut bottom, mut pixels) = (start, ink.b, ink.t, 0);
        while let Some((x, y)) = stack.pop() {
            if x >= edge {
                far = far.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
                pixels += 1;
            }
            for yy in y.saturating_sub(1).max(ink.t)..=(y + 1).min(ink.b - 1) {
                for xx in x.saturating_sub(1).max(start)..=(x + 1).min(ink.r - 1) {
                    let k = offset(xx, yy);
                    if !visited[k] && marked(xx, yy) {
                        visited[k] = true;
                        stack.push((xx, yy));
                    }
                }
            }
        }
        if pixels < 4 || far < edge + 1 || bottom - top < 2 {
            continue;
        }
        if far + 1 == ink.r {
            return Some(false);
        }
        let mut dot = Area {
            l: ink.r,
            t: ink.b,
            r: 0,
            b: 0,
        };
        for x in far + 1..ink.r {
            for y in ink.t..ink.b {
                if marked(x, y) {
                    dot.l = dot.l.min(x);
                    dot.r = x + 1;
                    dot.t = dot.t.min(y);
                    dot.b = dot.b.max(y + 1);
                }
            }
        }
        return ((1..=3).contains(&(dot.l - far - 1))
            && dot.r == ink.r
            && dot.width() <= 3
            && dot.height() <= 3
            && dot.t >= ink.t + ink.height() / 2)
            .then_some(true);
    }
    None
}

fn apply_evidence(original: &mut OcrLine, mut alternatives: Vec<OcrLine>) {
    if alternatives.len() == 2 && alternatives[0].text == alternatives[1].text {
        if let Some(mut verified) = alternatives.pop() {
            verified.ocr_readings_disagree |= original.ocr_readings_disagree;
            *original = verified;
        }
    } else if !alternatives.is_empty() {
        original.ocr_readings_disagree = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use rust_protocol::{PhysicalPoint, PhysicalQuad, PhysicalRect};

    fn line(text: &str) -> OcrLine {
        let p = |x, y| PhysicalPoint { x, y };
        OcrLine {
            text: text.to_owned(),
            confidence_milli: 1000,
            ocr_readings_disagree: false,
            bounds: PhysicalRect {
                x: 20,
                y: 8,
                width: 60,
                height: 18,
            },
            quad: Some(PhysicalQuad {
                points: [p(20, 8), p(80, 8), p(80, 26), p(20, 26)],
            }),
        }
    }

    #[test]
    fn only_an_attached_letter_stroke_with_separate_low_dot_can_justify_both_changes() {
        let paper = [245; 3];
        let mut image = RgbImage::from_pixel(120, 50, Rgb(paper));
        let proposal = Proposal {
            ink: Area {
                l: 21,
                t: 11,
                r: 85,
                b: 22,
            },
            paper,
            peak: 12,
            strength: 0,
        };
        let bounds = Area::rect(line("Read the screer").bounds);
        for y in [20, 21] {
            image.put_pixel(84, y, Rgb([233; 3]));
        }
        assert_eq!(clipped_stroke(&image, proposal, bounds), None);
        for (x, y) in [(79, 14), (80, 14), (81, 15), (81, 16), (81, 17)] {
            image.put_pixel(x, y, Rgb([233; 3]));
        }
        assert_eq!(clipped_stroke(&image, proposal, bounds), Some(true));
        image.put_pixel(84, 12, Rgb([233; 3]));
        assert_eq!(clipped_stroke(&image, proposal, bounds), None);
        let no_dot = Proposal {
            ink: Area {
                r: 82,
                ..proposal.ink
            },
            ..proposal
        };
        assert_eq!(clipped_stroke(&image, no_dot, bounds), Some(false));
        image.put_pixel(80, 14, Rgb(paper));
        assert_eq!(clipped_stroke(&image, no_dot, bounds), None);
    }

    #[test]
    fn a_confirmation_can_only_change_the_final_lowercase_letter_and_observed_period() {
        assert!(terminal_edit("Read the screer", "Read the screen.", true));
        assert!(terminal_edit("Read the sectox", "Read the sector", false));
        for (a, b, dot) in [
            ("Read the screer", "Read the screen.", false),
            ("Read the screer", "Read the screen", true),
            ("Read the screer", "Read a screen.", true),
            ("Read the sbreer", "Read the screen.", true),
            ("Read the screen", "Read the screen.", true),
            ("Read 980 screer", "Read 980 screen.", true),
            ("Read the Screen", "Read the Screer", false),
            ("Read the /screer", "Read the /screen.", true),
            ("Read the file.exe", "Read the file.exr", false),
        ] {
            assert!(!terminal_edit(a, b, dot), "{a}: {b}");
        }
    }

    #[test]
    fn exactly_two_identical_alternates_replace_one_line_and_preserve_existing_warnings() {
        let old = line("Read the screer");
        let mut alt = line("Read the screen.");
        alt.confidence_milli = 992;
        let mut marked = old.clone();
        apply_evidence(&mut marked, vec![alt.clone()]);
        assert!(marked.ocr_readings_disagree);
        assert_eq!(marked.text, old.text);
        assert_eq!(marked.quad, old.quad);
        assert_eq!(marked.confidence_milli, 1000);
        let mut conflict = old.clone();
        apply_evidence(&mut conflict, vec![alt.clone(), line("Read the screet.")]);
        assert!(conflict.ocr_readings_disagree);
        assert_eq!(conflict.text, old.text);
        apply_evidence(&mut marked, vec![alt.clone(), alt.clone()]);
        assert!(marked.ocr_readings_disagree);
        assert_eq!(marked.text, alt.text);
        assert_eq!(marked.confidence_milli, 992);
        let mut clean = old.clone();
        apply_evidence(&mut clean, vec![]);
        assert_eq!(clean, old);
        apply_evidence(&mut clean, vec![alt.clone(), alt.clone()]);
        assert_eq!(clean, alt);
    }

    #[test]
    fn neighbouring_control_or_reversed_reading_edge_cannot_own_the_tail() {
        let original = line("Read the screer");
        let window = measurement_area(&original, 140, 60).unwrap();
        let mut neighbour = line("UI control");
        neighbour.bounds.x = 84;
        let mut rows = [original, neighbour];
        assert!(overlaps_other(window, 0, &rows));
        rows[1].bounds.x = 120;
        assert!(!overlaps_other(window, 0, &rows));
        rows[0].quad.as_mut().unwrap().points.rotate_left(2);
        assert!(measurement_area(&rows[0], 140, 60).is_none());
    }
}
