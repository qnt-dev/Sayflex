use image::{DynamicImage, RgbImage, RgbaImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

use super::{
    Area, CancellationToken, OcrError, PpOcrAdapter, Proposal, covers_original_strokes, difference,
};

pub(super) const MAX_PROPOSALS: usize = 2;
pub(super) const SCALES: [u32; 2] = [2, 3];

const MIN_PEAK: u8 = 64;
const INK_THRESHOLD: u8 = 8;
const MOAT: u32 = 4;
const WINDOW_WIDTH: u32 = 80;
const WINDOW_HEIGHT: u32 = 60;
const CONFIDENCE: u16 = 975;

pub(super) fn measure_candidate(image: &RgbImage, cells: Area, paper: [u8; 3]) -> Option<Proposal> {
    let (w, h) = image.dimensions();
    let search = cells.padded(MOAT, MOAT, w, h);
    let contrast = |x, y| difference(&image.get_pixel(x, y).0, paper);
    let mut ink = Area {
        l: search.r,
        t: search.b,
        r: search.l,
        b: search.t,
    };
    let (mut peak, mut pixels) = (0, 0);
    for y in search.t..search.b {
        for x in search.l..search.r {
            let value = contrast(x, y);
            if value >= INK_THRESHOLD {
                ink.l = ink.l.min(x);
                ink.t = ink.t.min(y);
                ink.r = ink.r.max(x + 1);
                ink.b = ink.b.max(y + 1);
                peak = peak.max(value);
                pixels += 1;
            }
        }
    }
    if peak < MIN_PEAK
        || !(4..=9).contains(&ink.width())
        || !(9..=16).contains(&ink.height())
        || ink.height() < 2 * ink.width()
    {
        return None;
    }
    let moat = ink.padded(MOAT, MOAT, w, h);
    if moat.width() != ink.width() + 2 * MOAT
        || moat.height() != ink.height() + 2 * MOAT
        || window(ink, w, h).is_none()
        || (moat.t..moat.b).any(|y| {
            (moat.l..moat.r).any(|x| {
                (!(ink.l..ink.r).contains(&x) || !(ink.t..ink.b).contains(&y))
                    && contrast(x, y) >= INK_THRESHOLD
            })
        })
    {
        return None;
    }

    // Only the shape with a short, left-facing head and a straight stem
    // qualifies for re-reading. A vertical bar or a serif I cannot pass.
    let strong = (peak / 6).max(24);
    let run = |y| {
        let start = (ink.l..ink.r).find(|&x| contrast(x, y) >= strong)?;
        let end = (ink.l..ink.r).rev().find(|&x| contrast(x, y) >= strong)? + 1;
        (start..end)
            .all(|x| contrast(x, y) >= strong)
            .then_some((start, end))
    };
    let stem = run(ink.b - 1)?;
    let shoulder = ink.t + ink.height().div_ceil(3);
    if stem.1 - stem.0 > 3
        || !(shoulder..ink.b).all(|y| run(y) == Some(stem))
        || !(ink.t..shoulder)
            .any(|y| run(y).is_some_and(|(left, right)| left + 2 <= stem.0 && right == stem.1))
        || (ink.t..shoulder).any(|y| (stem.1..ink.r).any(|x| contrast(x, y) >= strong))
    {
        return None;
    }
    Some(Proposal {
        ink,
        strength: u32::from(peak) * pixels,
        peak,
        paper,
    })
}

fn window(ink: Area, width: u32, height: u32) -> Option<Area> {
    let l = (ink.l + ink.width() / 2).checked_sub(WINDOW_WIDTH / 2)?;
    let t = (ink.t + ink.height() / 2).checked_sub(WINDOW_HEIGHT / 2)?;
    let (r, b) = (l + WINDOW_WIDTH, t + WINDOW_HEIGHT);
    (r <= width && b <= height).then_some(Area { l, t, r, b })
}

impl PpOcrAdapter {
    pub(super) fn confirm_tiny_one(
        &self,
        image: &RgbaImage,
        proposal: Proposal,
        policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<Option<OcrLine>, OcrError> {
        let Some(window) = window(proposal.ink, image.width(), image.height()) else {
            return Ok(None);
        };
        let patch = imageops::crop_imm(image, window.l, window.t, window.width(), window.height())
            .to_image();
        let mut confidence = u16::MAX;
        for scale in SCALES {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let mut scaled = imageops::resize(
                &patch,
                window.width() * scale,
                window.height() * scale,
                imageops::FilterType::Nearest,
            );
            // The dark native glyph can be read at 2x, but its detector box
            // may drop the bottom of its stem. Confirm this read on white.
            let paper = if scale == 2 && proposal.paper.iter().all(|channel| *channel < 128) {
                for pixel in scaled.pixels_mut() {
                    let shade = 255 - difference(&pixel.0[..3], proposal.paper);
                    pixel.0[..3].fill(shade);
                }
                [255; 3]
            } else {
                proposal.paper
            };
            let rgb = DynamicImage::ImageRgba8(scaled.clone()).to_rgb8();
            let read =
                self.recognize_once(&scaled, &std::sync::Arc::new(rgb), policy, cancellation)?;
            let ink = proposal.ink;
            let local = Proposal {
                ink: Area {
                    l: (ink.l - window.l) * scale,
                    t: (ink.t - window.t) * scale,
                    r: (ink.r - window.l) * scale,
                    b: (ink.b - window.t) * scale,
                },
                paper,
                ..proposal
            };
            let [line] = read.lines.as_slice() else {
                return Ok(None);
            };
            if !confirms_ink(&rgb, local, line, scale) {
                return Ok(None);
            }
            confidence = confidence.min(line.confidence_milli);
        }

        // The box belongs to original capture pixels, not the enlarged
        // detector box or its padding. It never replaces an existing line.
        let ink = proposal.ink;
        let (left, top, right, bottom) = (ink.l as i32, ink.t as i32, ink.r as i32, ink.b as i32);
        let point = |x, y| PhysicalPoint { x, y };
        Ok(Some(OcrLine {
            text: "1".to_owned(),
            confidence_milli: confidence,
            bounds: PhysicalRect {
                x: left,
                y: top,
                width: ink.width(),
                height: ink.height(),
            },
            quad: Some(PhysicalQuad {
                points: [
                    point(left, top),
                    point(right, top),
                    point(right, bottom),
                    point(left, bottom),
                ],
            }),
            ocr_readings_disagree: false,
        }))
    }
}

fn confirms_ink(image: &RgbImage, proposal: Proposal, line: &OcrLine, scale: u32) -> bool {
    let b = Area::rect(line.bounds);
    let ink = proposal.ink;
    line.text == "1"
        && !line.ocr_readings_disagree
        && line.confidence_milli >= CONFIDENCE
        && line.quad.is_some_and(|quad| quad.is_within(line.bounds))
        && b.l.abs_diff(ink.l) <= 8 * scale
        && b.r.abs_diff(ink.r) <= 8 * scale
        && b.t.abs_diff(ink.t) <= 8 * scale
        && b.b.abs_diff(ink.b) <= 8 * scale
        && covers_original_strokes(image, proposal, line, 95)
}

#[cfg(test)]
mod tests {
    use image::Rgb;

    use super::*;
    use crate::ppocr::missing_lines::{Recovery, proposals};

    const ORIGIN: (u32, u32) = (226, 188);

    fn shape(image: &mut RgbImage, x: u32, y: u32, ink: u8, rows: &[&str; 12]) {
        for (dy, row) in rows.iter().enumerate() {
            for (dx, glyph) in row.bytes().enumerate() {
                if glyph == b'#' {
                    image.put_pixel(x + dx as u32, y + dy as u32, Rgb([ink; 3]));
                }
            }
        }
    }

    const ONE: [&str; 12] = [
        "...###", "..####", "######", ".#.###", "...###", "...###", "...###", "...###", "...###",
        "...###", "...###", "...###",
    ];
    const BAR: [&str; 12] = [
        "...###", "...###", "...###", "...###", "...###", "...###", "...###", "...###", "...###",
        "...###", "...###", "...###",
    ];
    const SERIF_I: [&str; 12] = [
        "######", "..##..", "..##..", "..##..", "..##..", "..##..", "..##..", "..##..", "..##..",
        "..##..", "..##..", "######",
    ];

    #[test]
    fn compact_one_is_proposed_at_either_grid_parity_without_touching_claims() {
        for (paper, ink) in [(255, 34), (20, 230)] {
            for offset in [0, 1] {
                let (x, y) = (ORIGIN.0 + offset, ORIGIN.1 + offset);
                let mut image = RgbImage::from_pixel(420, 280, Rgb([paper; 3]));
                shape(&mut image, x, y, ink, &ONE);
                let token = CancellationToken::new();
                let found = proposals(&image, &[], &token, Recovery::Faint).unwrap();
                let exact = Area {
                    l: x,
                    t: y,
                    r: x + 6,
                    b: y + 12,
                };
                assert!(found.words.is_empty());
                let [candidate] = found.tiny_ones.as_slice() else {
                    panic!("the isolated digit should be proposed exactly once");
                };
                assert_eq!(candidate.ink, exact);
                assert!(
                    proposals(&image, &[exact], &token, Recovery::Faint)
                        .unwrap()
                        .tiny_ones
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn vertical_marks_faint_ink_and_a_crowded_moat_do_not_nominate_a_one() {
        for (rows, ink, crowd) in [
            (&BAR, 34, false),
            (&SERIF_I, 34, false),
            (&ONE, 238, false),
            (&ONE, 34, true),
        ] {
            let mut image = RgbImage::from_pixel(420, 280, Rgb([255; 3]));
            let (x, y) = ORIGIN;
            shape(&mut image, x, y, ink, rows);
            if crowd {
                image.put_pixel(x + 8, y + 8, Rgb([34; 3]));
            }
            assert!(
                proposals(&image, &[], &CancellationToken::new(), Recovery::Faint)
                    .unwrap()
                    .tiny_ones
                    .is_empty()
            );
        }

        let (x, y) = ORIGIN;
        let mut image = RgbImage::from_pixel(420, 280, Rgb([255; 3]));
        shape(&mut image, x, y, 34, &ONE);
        let cells = Area {
            l: x,
            t: y,
            r: x + 5,
            b: y + 12,
        };
        assert!(measure_candidate(&image, cells, [255; 3]).is_some());
        // This pixel is beyond the measurement search, inside the final moat.
        image.put_pixel(x + 9, y + 8, Rgb([34; 3]));
        assert!(measure_candidate(&image, cells, [255; 3]).is_none());
    }

    #[test]
    fn scaled_read_must_confirm_a_single_digit_and_cover_its_stem() {
        let mut image = RgbImage::from_pixel(150, 110, Rgb([255; 3]));
        let ink = Area {
            l: 70,
            t: 44,
            r: 76,
            b: 56,
        };
        shape(&mut image, ink.l, ink.t, 34, &ONE);
        let candidate = Proposal {
            ink,
            strength: 0,
            peak: 221,
            paper: [255; 3],
        };
        let point = |x, y| PhysicalPoint { x, y };
        let mut line = OcrLine {
            text: "1".to_owned(),
            confidence_milli: 1000,
            bounds: PhysicalRect {
                x: 68,
                y: 42,
                width: 10,
                height: 16,
            },
            quad: Some(PhysicalQuad {
                points: [point(68, 42), point(78, 42), point(78, 58), point(68, 58)],
            }),
            ocr_readings_disagree: false,
        };
        assert!(confirms_ink(&image, candidate, &line, 2));
        for token in ["I", "|", "11", " 1 "] {
            line.text = token.to_owned();
            assert!(!confirms_ink(&image, candidate, &line, 2));
        }
        line.text = "1".to_owned();
        line.confidence_milli = CONFIDENCE - 1;
        assert!(!confirms_ink(&image, candidate, &line, 2));
        line.confidence_milli = 1000;
        line.ocr_readings_disagree = true;
        assert!(!confirms_ink(&image, candidate, &line, 2));
        line.ocr_readings_disagree = false;
        line.quad = Some(PhysicalQuad {
            points: [point(68, 42), point(78, 42), point(78, 53), point(68, 53)],
        });
        assert!(!confirms_ink(&image, candidate, &line, 2));
    }
}
