use image::{DynamicImage, RgbImage, RgbaImage, imageops};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalRect};

use super::{CancellationToken, DETECTION_SIDE_LIMIT, OcrDocument, OcrError, PpOcrAdapter};

mod clipped_end;
mod compact_badge;
mod native_clipped;
mod tiny_one;

const CELL_W: u32 = 12;
const CELL_H: u32 = 6;
const MAX_ACTIVE_CELLS: usize = 1536;
const MAX_NATIVE_REGIONS: usize = 16;
const MAX_FAINT_REGIONS: usize = 4;
const FAINT_PEAK_MAX: u8 = 32;

// Half-open original-pixel coordinates.
#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
struct Area {
    l: u32,
    t: u32,
    r: u32,
    b: u32,
}
impl Area {
    fn width(self) -> u32 {
        self.r - self.l
    }
    fn height(self) -> u32 {
        self.b - self.t
    }
    fn padded(self, x: u32, y: u32, w: u32, h: u32) -> Self {
        Self {
            l: self.l.saturating_sub(x),
            t: self.t.saturating_sub(y),
            r: self.r.saturating_add(x).min(w),
            b: self.b.saturating_add(y).min(h),
        }
    }
    fn overlaps(self, other: Self) -> bool {
        self.l < other.r && other.l < self.r && self.t < other.b && other.t < self.b
    }
    fn rect(rect: PhysicalRect) -> Self {
        Self {
            l: rect.x.max(0) as u32,
            t: rect.y.max(0) as u32,
            r: (i64::from(rect.x) + i64::from(rect.width)).max(0) as u32,
            b: (i64::from(rect.y) + i64::from(rect.height)).max(0) as u32,
        }
    }
}

#[derive(Clone, Copy)]
struct Proposal {
    ink: Area,
    strength: u32,
    peak: u8,
    paper: [u8; 3],
}

#[derive(Default)]
struct Proposals {
    words: Vec<Proposal>,
    tiny_ones: Vec<Proposal>,
}

#[cfg(test)]
impl Proposals {
    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.tiny_ones.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Recovery {
    Native,
    Faint,
}

impl Recovery {
    fn for_frame(w: u32, h: u32, lines: usize) -> Option<Self> {
        let area = u64::from(w) * u64::from(h);
        if w.max(h) > DETECTION_SIDE_LIMIT {
            return (area <= 12_000_000 && lines <= 128).then_some(Self::Native);
        }
        (lines <= 8 && w.max(h) >= 640 && w.min(h) >= 240 && area <= 2_000_000)
            .then_some(Self::Faint)
    }
}

// Enhance only a copy of the native-pixel window. All returned coordinates
// and ink measurements refer to the original capture.
fn boost_contrast(image: &mut RgbaImage, paper: [u8; 3], gain: i16) {
    for pixel in image.pixels_mut() {
        for (value, background) in pixel.0[..3].iter_mut().zip(paper) {
            let base = i16::from(background);
            *value = (base + gain * (i16::from(*value) - base)).clamp(0, 255) as u8;
        }
    }
}

impl PpOcrAdapter {
    fn read_window(
        &self,
        image: &RgbaImage,
        area: Area,
        paper: [u8; 3],
        gain: i16,
        policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError> {
        let mut patch =
            imageops::crop_imm(image, area.l, area.t, area.width(), area.height()).to_image();
        if gain > 1 {
            boost_contrast(&mut patch, paper, gain);
        }
        let rgb = DynamicImage::ImageRgba8(patch.clone()).to_rgb8();
        self.recognize_once(&patch, &std::sync::Arc::new(rgb), policy, cancellation)
    }

    pub(super) fn recover_missing_detections(
        &self,
        image: &RgbaImage,
        rgb: &RgbImage,
        policy: &OcrLanguagePolicy,
        document: &mut OcrDocument,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let (w, h) = image.dimensions();
        let Some(mode) = Recovery::for_frame(w, h, document.lines.len()) else {
            return self.recover_compact_badge(rgb, policy, document, cancellation);
        };
        let previous_len = document.lines.len();
        let claimed: Vec<_> = document
            .lines
            .iter()
            .map(|line| Area::rect(line.bounds))
            .collect();
        let mut windows = 0;
        let mut recovered_language: Option<Option<String>> = None;
        let Proposals {
            words: mut candidates,
            tiny_ones,
        } = proposals(rgb, &claimed, cancellation, mode)?;
        if mode == Recovery::Faint {
            candidates.retain(|p| (8..=FAINT_PEAK_MAX).contains(&p.peak));
        }
        let (region_limit, window_limit, single_read_min) = match mode {
            Recovery::Native => (MAX_NATIVE_REGIONS, MAX_NATIVE_REGIONS * 2, 960),
            Recovery::Faint => (MAX_FAINT_REGIONS, 4, 980),
        };
        candidates.truncate(region_limit);
        if mode == Recovery::Faint {
            candidates.sort_by_key(|p| (p.ink.t, p.ink.l));
        }
        for proposal in candidates {
            let native_low_contrast = mode == Recovery::Native && proposal.peak <= FAINT_PEAK_MAX;
            let margins: &[(u32, u32, i16)] = if mode == Recovery::Faint || native_low_contrast {
                &[(48, 24, 7), (36, 20, 5)]
            } else {
                &[(36, 20, 1), (48, 24, 1)]
            };
            let mut pending = None;
            for &(pad_x, pad_y, gain) in margins {
                if cancellation.is_cancelled() {
                    return Err(OcrError::Cancelled);
                }
                if windows >= window_limit || (gain == 5 && pending.is_none()) {
                    break;
                }
                windows += 1;
                let area = proposal.ink.padded(pad_x, pad_y, w, h);
                let local =
                    match self.read_window(image, area, proposal.paper, gain, policy, cancellation)
                    {
                        Ok(local) => local,
                        Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                        Err(_) => continue,
                    };
                let mut owned = local
                    .lines
                    .into_iter()
                    .filter_map(|line| match_line(line, area, proposal.ink));
                let Some(line) = owned.next() else { continue };
                if (mode == Recovery::Faint && line.confidence_milli < 950)
                    || (gain > 1 && !covers_original_strokes(rgb, proposal, &line, 95))
                {
                    continue;
                }
                if owned.next().is_some() {
                    break;
                }
                if document
                    .lines
                    .iter()
                    .any(|other| Area::rect(other.bounds).overlaps(Area::rect(line.bounds)))
                {
                    break;
                }
                if let Some(prior) = &pending
                    && prior != &line.text
                {
                    break;
                }
                // On a large frame, two differently enhanced windows must
                // agree before adding a line whose original contrast is low.
                if (!native_low_contrast && line.confidence_milli >= single_read_min)
                    || pending.is_some()
                {
                    recovered_language = Some(match &recovered_language {
                        Some(previous) if previous != &local.language => None,
                        _ => local.language,
                    });
                    document.lines.push(line);
                    break;
                }
                pending = Some(line.text);
            }
            if windows >= window_limit {
                break;
            }
        }
        if previous_len == 0
            && let Some(language) = recovered_language
        {
            document.language = language;
        }
        if previous_len > 0 {
            match mode {
                Recovery::Native => self.check_native_clipped_lines(
                    image,
                    rgb,
                    policy,
                    &mut document.lines,
                    previous_len,
                    cancellation,
                )?,
                Recovery::Faint => self.check_one_clipped_end(
                    image,
                    rgb,
                    policy,
                    &mut document.lines,
                    previous_len,
                    cancellation,
                )?,
            }
        }
        for proposal in tiny_ones {
            if window_limit - windows < tiny_one::SCALES.len() {
                break;
            }
            if document
                .lines
                .iter()
                .any(|line| Area::rect(line.bounds).overlaps(proposal.ink))
            {
                continue;
            }
            // Reserve the pair together so this fallback cannot increase
            // the original local inference budget or displace word recovery.
            windows += tiny_one::SCALES.len();
            match self.confirm_tiny_one(image, proposal, policy, cancellation) {
                Ok(Some(line)) => document.lines.push(line),
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                _ => {}
            }
        }
        Ok(())
    }
}

fn match_line(mut line: OcrLine, window: Area, ink: Area) -> Option<OcrLine> {
    let has_words = line
        .text
        .split_whitespace()
        .filter(|word| word.chars().filter(|ch| ch.is_alphabetic()).take(2).count() >= 2)
        .take(2)
        .count()
        >= 2;
    let has_unspaced_script = line
        .text
        .chars()
        .filter(|&ch| {
            matches!(ch,
        '\u{3040}'..='\u{30ff}'|'\u{3400}'..='\u{9fff}'|'\u{ac00}'..='\u{d7a3}')
        })
        .take(4)
        .count()
        >= 4;
    if line.confidence_milli < 930
        || line.ocr_readings_disagree
        || !(has_words || has_unspaced_script)
    {
        return None;
    }
    let mut letters = line
        .text
        .chars()
        .filter(|ch| ch.is_alphabetic())
        .flat_map(char::to_lowercase);
    let first = letters.next()?;
    let second = letters.find(|&ch| ch != first)?;
    if !letters.any(|ch| ch != first && ch != second) {
        return None;
    }
    let local = line.quad?;
    if !local.is_within(line.bounds) {
        return None;
    }
    line.bounds.x += window.l as i32;
    line.bounds.y += window.t as i32;
    let q = line.quad.as_mut()?;
    for point in &mut q.points {
        point.x += window.l as i32;
        point.y += window.t as i32;
    }
    let b = Area::rect(line.bounds);
    // A plausible string somewhere else inside the search window does not
    // confirm this island. The ink envelope is measured without the model.
    if !b.overlaps(ink)
        || b.l.abs_diff(ink.l) > 10
        || b.r.abs_diff(ink.r) > 10
        || b.t.abs_diff(ink.t) > 8
        || b.b.abs_diff(ink.b) > 8
        || b.l > ink.l + 2
        || b.r + 2 < ink.r
        || b.t > ink.t + 2
        || b.b + 2 < ink.b
    {
        return None;
    }
    Some(line)
}

fn difference(a: &[u8], b: [u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn covers_original_strokes(
    image: &RgbImage,
    proposal: Proposal,
    line: &OcrLine,
    required_percent: u32,
) -> bool {
    let Some(quad) = line.quad else { return false };
    let mut total = 0;
    let mut covered = 0;
    for y in proposal.ink.t..proposal.ink.b {
        for x in proposal.ink.l..proposal.ink.r {
            if difference(&image.get_pixel(x, y).0, proposal.paper) < 8 {
                continue;
            }
            total += 1;
            let inside = (0..4).all(|i| {
                let a = quad.points[i];
                let b = quad.points[(i + 1) % 4];
                let dx = i64::from(b.x) - i64::from(a.x);
                let dy = i64::from(b.y) - i64::from(a.y);
                dx * (2 * (i64::from(y) - i64::from(a.y)) + 1)
                    >= dy * (2 * (i64::from(x) - i64::from(a.x)) + 1)
            });
            covered += u32::from(inside);
        }
    }
    total > 0 && covered * 100 >= total * required_percent
}

fn page_paper(image: &RgbImage) -> Option<[u8; 3]> {
    let (w, h) = image.dimensions();
    let mut samples = Vec::with_capacity(25);
    for cy in 0..5 {
        for cx in 0..5 {
            samples.push(
                image
                    .get_pixel((2 * cx + 1) * w / 10, (2 * cy + 1) * h / 10)
                    .0,
            );
        }
    }
    let paper = std::array::from_fn(|channel| {
        let mut values: Vec<_> = samples.iter().map(|s| s[channel]).collect();
        values.select_nth_unstable(12);
        values[12]
    });
    (samples
        .iter()
        .filter(|s| difference(s.as_slice(), paper) <= 5)
        .count()
        >= 20)
        .then_some(paper)
}

fn proposals(
    image: &RgbImage,
    claimed: &[Area],
    cancellation: &CancellationToken,
    mode: Recovery,
) -> Result<Proposals, OcrError> {
    let (w, h) = image.dimensions();
    let Some(paper) = page_paper(image) else {
        return Ok(Proposals::default());
    };
    let cols = w.div_ceil(CELL_W) as usize;
    let rows = h.div_ceil(CELL_H) as usize;
    // 0 = empty, 1 = unvisited ink, 2 = claimed/visited.
    let mut grid = vec![0u8; cols * rows];
    for b in claimed.iter().copied() {
        for cy in b.t.min(h) / CELL_H..b.b.min(h).div_ceil(CELL_H) {
            let row = &mut grid[cy as usize * cols..(cy as usize + 1) * cols];
            row[(b.l.min(w) / CELL_W) as usize..(b.r.min(w).div_ceil(CELL_W)) as usize].fill(2);
        }
    }
    let raw = image.as_raw();
    let stride = w as usize * 3;
    let mut active = 0;
    // Sampling every third pixel can drop narrow strokes of very small type.
    let step = 2;
    let horizontal_reach = match mode {
        Recovery::Native => 1,
        Recovery::Faint => 2,
    };
    for y in (0..h as usize).step_by(step) {
        if y % 48 == 0 && cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let row = &raw[y * stride..(y + 1) * stride];
        let grid_row = &mut grid[(y / CELL_H as usize) * cols..][..cols];
        for (index, pixel) in row.chunks_exact(3).step_by(step).enumerate() {
            if difference(pixel, paper) < 8 {
                continue;
            }
            let x = index * step;
            let cell = &mut grid_row[x / CELL_W as usize];
            if *cell != 0 {
                continue;
            }
            // A smooth shade change is not a glyph edge.
            let probe = (x + 2).min(w as usize - 1) * 3;
            let left = x.saturating_sub(2) * 3;
            let color = [pixel[0], pixel[1], pixel[2]];
            if difference(&row[probe..probe + 3], color) < 6
                && difference(&row[left..left + 3], color) < 6
            {
                continue;
            }
            *cell = 1;
            active += 1;
            if active > MAX_ACTIVE_CELLS {
                return Ok(Proposals::default());
            }
        }
    }
    let mut result = Proposals::default();
    for start in 0..grid.len() {
        if grid[start] != 1 {
            continue;
        }
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let (x, y) = (start % cols, start / cols);
        let mut cells = (x, y, x, y);
        let mut stack = vec![start];
        grid[start] = 2;
        while let Some(id) = stack.pop() {
            let (x, y) = (id % cols, id / cols);
            cells = (
                cells.0.min(x),
                cells.1.min(y),
                cells.2.max(x),
                cells.3.max(y),
            );
            for cy in y.saturating_sub(1)..=(y + 1).min(rows - 1) {
                for cx in x.saturating_sub(horizontal_reach)..=(x + horizontal_reach).min(cols - 1)
                {
                    let next = cy * cols + cx;
                    if grid[next] == 1 {
                        grid[next] = 2;
                        stack.push(next);
                    }
                }
            }
        }
        let area = Area {
            l: cells.0 as u32 * CELL_W,
            t: cells.1 as u32 * CELL_H,
            r: ((cells.2 as u32 + 1) * CELL_W).min(w),
            b: ((cells.3 as u32 + 1) * CELL_H).min(h),
        };
        if area.width() > 360 || area.height() > 30 {
            continue;
        }
        if let Some(candidate) = measure_ink(image, area.padded(6, 4, w, h), paper, mode)
            && !claimed.iter().any(|b| b.overlaps(candidate.ink))
        {
            result.words.push(candidate);
        } else if result.tiny_ones.len() < tiny_one::MAX_PROPOSALS
            && area.width() <= 2 * CELL_W
            && area.height() <= 4 * CELL_H
            && let Some(candidate) = tiny_one::measure_candidate(image, area, paper)
            && !claimed.iter().any(|b| b.overlaps(candidate.ink))
            && !result
                .tiny_ones
                .iter()
                .any(|p| p.ink.overlaps(candidate.ink))
        {
            result.tiny_ones.push(candidate);
        }
    }
    result.words.sort_by_key(|p| std::cmp::Reverse(p.strength));
    Ok(result)
}

fn measure_ink(image: &RgbImage, region: Area, paper: [u8; 3], mode: Recovery) -> Option<Proposal> {
    let mut ink = Area {
        l: region.r,
        t: region.b,
        r: region.l,
        b: region.t,
    };
    let mut columns = vec![false; region.width() as usize];
    let mut pixels = 0;
    let mut peak = 0;
    let mut busy_rows = 0;
    for y in region.t..region.b {
        let mut previous = false;
        let mut starts = 0;
        for x in region.l..region.r {
            let contrast = difference(&image.get_pixel(x, y).0, paper);
            let marked = contrast >= 8;
            let edge = x == region.l || x + 1 == region.r || y == region.t || y + 1 == region.b;
            if edge && (marked || (mode == Recovery::Faint && contrast > 3)) {
                return None;
            }
            if marked {
                ink.l = ink.l.min(x);
                ink.t = ink.t.min(y);
                ink.r = ink.r.max(x + 1);
                ink.b = ink.b.max(y + 1);
                columns[(x - region.l) as usize] = true;
                starts += u32::from(!previous);
                peak = peak.max(contrast);
                pixels += 1;
            }
            previous = marked;
        }
        busy_rows += u32::from(starts >= 4);
    }
    if pixels < 24
        || busy_rows < 2
        || !(4..=18).contains(&ink.height())
        || !(20..=320).contains(&ink.width())
        || ink.width() < 2 * ink.height()
        || pixels * 100 > ink.width() * ink.height() * 70
    {
        return None;
    }
    let mut occupied = columns[(ink.l - region.l) as usize..(ink.r - region.l) as usize]
        .split(|&v| !v)
        .filter(|part| !part.is_empty());
    occupied.nth(2)?;
    Some(Proposal {
        ink,
        strength: u32::from(peak) * pixels,
        peak,
        paper,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use rust_protocol::{PhysicalPoint, PhysicalQuad};

    fn area(l: u32, t: u32, r: u32, b: u32) -> Area {
        Area { l, t, r, b }
    }
    fn glyphs(image: &mut RgbImage, x: u32, y: u32) -> Area {
        // Several separate upright stems, crossbars and gaps at low contrast.
        for offset in [0, 6, 12, 23, 30, 37, 45] {
            for dy in 0..8 {
                for dx in 0..3 {
                    if dx < 2 || dy == 0 || dy == 4 {
                        image.put_pixel(x + offset + dx, y + dy, Rgb([220, 222, 224]));
                    }
                }
            }
        }
        area(x, y, x + 48, y + 8)
    }

    #[test]
    fn a_claimed_line_does_not_hide_the_same_ink_at_another_position() {
        let mut image = RgbImage::from_pixel(420, 210, Rgb([243, 245, 247]));
        let first = glyphs(&mut image, 51, 48);
        let second = glyphs(&mut image, 51, 74);
        let token = CancellationToken::new();
        let all = proposals(&image, &[], &token, Recovery::Native)
            .unwrap()
            .words;
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|item| item.ink == first));
        assert!(all.iter().any(|item| item.ink == second));
        let claimed = first.padded(3, 3, image.width(), image.height());
        let missing = proposals(&image, &[claimed], &token, Recovery::Native)
            .unwrap()
            .words;
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].ink, second);
        assert!(
            proposals(&image, &[first, second], &token, Recovery::Native)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn blank_smooth_shading_and_an_isolated_icon_do_not_nominate_windows() {
        let mut paper = RgbImage::from_pixel(480, 180, Rgb([243; 3]));
        let token = CancellationToken::new();
        assert!(
            proposals(&paper, &[], &token, Recovery::Native)
                .unwrap()
                .is_empty()
        );
        for y in 40..51 {
            for x in 100..108 {
                paper.put_pixel(x, y, Rgb([95; 3]));
            }
        }
        assert!(
            proposals(&paper, &[], &token, Recovery::Native)
                .unwrap()
                .is_empty()
        );
        let grad = RgbImage::from_fn(480, 180, |x, y| {
            Rgb([220 + ((x / 24 + y / 40) % 20) as u8; 3])
        });
        assert!(
            proposals(&grad, &[], &token, Recovery::Native)
                .unwrap()
                .is_empty()
        );
        assert!(
            proposals(&grad, &[], &token, Recovery::Faint)
                .unwrap()
                .is_empty()
        );
        token.cancel();
        assert!(matches!(
            proposals(&paper, &[], &token, Recovery::Native),
            Err(OcrError::Cancelled)
        ));
    }

    fn line(text: &str, score: u16) -> OcrLine {
        let point = |x, y| PhysicalPoint { x, y };
        OcrLine {
            text: text.into(),
            confidence_milli: score,
            bounds: PhysicalRect {
                x: 33,
                y: 18,
                width: 50,
                height: 11,
            },
            quad: Some(PhysicalQuad {
                points: [point(33, 18), point(83, 18), point(83, 29), point(33, 29)],
            }),
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn independent_worker_text_must_cover_the_proposed_ink_and_keep_its_physical_quad() {
        let window = area(400, 260, 540, 310);
        let ink = area(435, 280, 482, 288);
        let recovered = match_line(line("A new caption", 982), window, ink).unwrap();
        assert_eq!(Area::rect(recovered.bounds), area(433, 278, 483, 289));
        assert_eq!(
            recovered.quad.unwrap().points[0],
            PhysicalPoint { x: 433, y: 278 }
        );
        assert!(match_line(line("A new caption", 982), window, area(435, 310, 482, 318)).is_none());
        assert!(match_line(line("A new caption", 910), window, ink).is_none());
        assert!(match_line(line("II II II", 998), window, ink).is_none());
        assert!(match_line(line("1 2 1", 998), window, ink).is_none());
        assert!(match_line(line("翻译屏幕区域", 982), window, ink).is_some());
    }

    #[test]
    fn modest_sparse_frames_can_retry_within_the_original_size_and_call_limits() {
        assert_eq!(Recovery::for_frame(1000, 600, 0), Some(Recovery::Faint));
        assert_eq!(Recovery::for_frame(1000, 600, 1), Some(Recovery::Faint));
        assert_eq!(Recovery::for_frame(1000, 600, 8), Some(Recovery::Faint));
        assert_eq!(Recovery::for_frame(1000, 600, 9), None);
        assert_eq!(Recovery::for_frame(520, 170, 0), None);
        assert_eq!(Recovery::for_frame(2000, 1200, 0), None);
        assert_eq!(Recovery::for_frame(3840, 2160, 2), Some(Recovery::Native));
    }

    #[test]
    fn enhancement_preserves_paper_and_alpha_for_light_and_dark_ink() {
        for (base, source, expected) in [(247, 236, 170), (27, 37, 97)] {
            let mut pixels = RgbaImage::from_pixel(2, 1, image::Rgba([base, base, base, 149]));
            pixels.put_pixel(1, 0, image::Rgba([source, source, source, 85]));
            boost_contrast(&mut pixels, [base; 3], 7);
            assert_eq!(pixels.get_pixel(0, 0).0, [base, base, base, 149]);
            assert_eq!(pixels.get_pixel(1, 0).0, [expected, expected, expected, 85]);
        }
    }

    #[test]
    fn faint_horizontal_word_gaps_remain_separate_from_the_neighbouring_line() {
        for (base, pen) in [(247, 237), (27, 37)] {
            let mut image = RgbImage::from_pixel(240, 150, Rgb([base; 3]));
            for y in [48, 74] {
                glyphs(&mut image, 48, y);
                glyphs(&mut image, 108, y);
            }
            for pixel in image.pixels_mut() {
                if pixel.0 == [220, 222, 224] {
                    *pixel = Rgb([pen; 3]);
                }
            }
            let regions = proposals(&image, &[], &CancellationToken::new(), Recovery::Faint)
                .unwrap()
                .words;
            assert_eq!(regions.len(), 2);
            for y in [48, 74] {
                assert!(
                    regions
                        .iter()
                        .any(|p| p.ink == area(48, y, 156, y + 8) && p.peak == 10)
                );
            }
        }
    }

    #[test]
    fn partial_faint_capture_only_nominates_the_unclaimed_neighbour() {
        let mut image = RgbImage::from_pixel(1000, 600, Rgb([243, 245, 247]));
        let first = glyphs(&mut image, 255, 237);
        let second = glyphs(&mut image, 258, 264);
        let claimed = first.padded(3, 4, image.width(), image.height());
        let regions = proposals(
            &image,
            &[claimed],
            &CancellationToken::new(),
            Recovery::Faint,
        )
        .unwrap()
        .words;
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].ink, second);
        assert!(!regions[0].ink.overlaps(claimed));

        let all_known = [claimed, second.padded(3, 4, image.width(), image.height())];
        assert!(
            proposals(
                &image,
                &all_known,
                &CancellationToken::new(),
                Recovery::Faint
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn enhanced_reading_must_cover_the_original_faint_strokes() {
        let paper = [243, 245, 247];
        let mut pixels = RgbImage::from_pixel(120, 70, Rgb(paper));
        let ink = glyphs(&mut pixels, 35, 20);
        let proposal = Proposal {
            ink,
            paper,
            peak: 23,
            strength: 0,
        };
        let mut recognized = line("A new caption", 991);
        assert!(covers_original_strokes(&pixels, proposal, &recognized, 95));
        let q = recognized.quad.as_mut().unwrap();
        q.points[1].x = 71;
        q.points[2].x = 71;
        assert!(!covers_original_strokes(&pixels, proposal, &recognized, 95));
    }
}
