//! Pixel work for drawing a translation where the source text was: what the
//! source glyphs look like (colour, height, stroke, marks just outside the OCR
//! box such as quotes) and a copy of the capture whose text areas are filled
//! from the surrounding background, so the translation is drawn straight onto
//! the picture instead of onto a plate.

use rust_platform_windows::screen_capture::RgbaFrame;

/// A half-open rectangle in capture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixelRect {
    pub(crate) left: i64,
    pub(crate) top: i64,
    pub(crate) right: i64,
    pub(crate) bottom: i64,
}

impl PixelRect {
    pub(crate) fn width(self) -> i64 {
        self.right - self.left
    }

    pub(crate) fn height(self) -> i64 {
        self.bottom - self.top
    }

    fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    pub(crate) fn inflate(self, horizontal: i64, vertical: i64) -> Self {
        Self {
            left: self.left - horizontal,
            top: self.top - vertical,
            right: self.right + horizontal,
            bottom: self.bottom + vertical,
        }
    }

    fn clip(self, width: i64, height: i64) -> Self {
        Self {
            left: self.left.clamp(0, width),
            top: self.top.clamp(0, height),
            right: self.right.clamp(0, width),
            bottom: self.bottom.clamp(0, height),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GlyphMetrics {
    pub(crate) ink: [u8; 3],
    pub(crate) background: [u8; 3],
    /// Rows and columns holding ink, widened over marks just outside the OCR
    /// box that belong to the same text (an opening quote, a trailing dot).
    pub(crate) extent: PixelRect,
    /// Capture-pixel boundary inside a verified gap beside a larger graphic.
    /// It applies to the padded repair and its background samples.
    pub(crate) repair_left_limit: Option<i64>,
    /// The densest band of rows, half-open: the capital height of text in
    /// capitals, the x-height of lowercase text. Its bottom is the baseline.
    /// Ascenders, descenders, comma tails and a busy background around the
    /// text are all far sparser.
    pub(crate) core: (i64, i64),
    /// Median horizontal run of ink, a measure of the stroke weight.
    pub(crate) stroke: f32,
    /// More ink of the same colour a word space or so beyond the left and
    /// right ends: text of the same line the OCR did not return, which a
    /// wider translation must not cover.
    pub(crate) continues: (bool, bool),
    /// Where the plain background to the right of the text ends: up to here
    /// a longer translation covers nothing but that background.
    pub(crate) free_right: i64,
}

/// Pixels kept between the measured text and unrecognised text continuing
/// its line: more than the margin around a rebuilt area.
const CONTINUATION_CLEARANCE: i64 = 3;

/// Largest channel difference from the background colour that still counts
/// as the same plain background (a card edge or a panel border exceeds it).
const PLAIN_BACKGROUND: u8 = 10;

/// Below this the box holds no text that stands out from its surroundings.
const MIN_TEXT_CONTRAST: u8 = 40;

/// Allows a few antialiased pixels where no full stroke crosses a line boundary.
const PALE_BOUNDARY_CONTRAST: u8 = 24;

fn rgb(frame: &RgbaFrame, x: i64, y: i64) -> Option<[u8; 3]> {
    if x < 0 || y < 0 {
        return None;
    }
    frame
        .pixel(u32::try_from(x).ok()?, u32::try_from(y).ok()?)
        .map(|[red, green, blue, _]| [red, green, blue])
}

fn distance(left: [u8; 3], right: [u8; 3]) -> u8 {
    left.iter()
        .zip(right)
        .map(|(left, right)| left.abs_diff(right))
        .max()
        .unwrap_or(0)
}

/// A proposed extension can be used only when every pixel agrees with the
/// measured background. Treat a crop edge or unavailable pixels as occupied.
pub(crate) fn is_plain_background(frame: &RgbaFrame, rect: PixelRect, background: [u8; 3]) -> bool {
    is_plain_outside_text(frame, rect, background, &[])
}

pub(crate) fn is_plain_outside_text(
    frame: &RgbaFrame,
    rect: PixelRect,
    background: [u8; 3],
    text: &[PixelRect],
) -> bool {
    !rect.is_empty()
        && rect.clip(i64::from(frame.rect.width), i64::from(frame.rect.height)) == rect
        && (rect.top..rect.bottom).all(|y| {
            (rect.left..rect.right).all(|x| {
                text.iter()
                    .any(|r| r.left <= x && x < r.right && r.top <= y && y < r.bottom)
                    || rgb(frame, x, y)
                        .is_some_and(|pixel| distance(pixel, background) <= PLAIN_BACKGROUND)
            })
        })
}

/// The fill can follow smooth shading and isolated straight dividers. Repeated
/// abrupt colour changes on both axes are evidence of detail it cannot restore.
pub(crate) fn has_detailed_background(frame: &RgbaFrame, rect: PixelRect) -> bool {
    let varied = |start: i64, end: i64, at: &dyn Fn(i64) -> Option<[u8; 3]>| {
        let span = end - start - 1;
        if span < 12 {
            return false;
        }
        let step = (span / 128).max(1) as usize;
        let (mut samples, mut edges) = (0, 0);
        for position in (start..end - 1).step_by(step) {
            if let (Some(a), Some(b)) = (at(position), at(position + 1)) {
                samples += 1;
                edges += usize::from(distance(a, b) >= 24);
            }
        }
        samples >= 12 && edges * 5 >= samples
    };
    [rect.top - 3, rect.bottom + 2]
        .iter()
        .any(|&y| varied(rect.left, rect.right, &|x| rgb(frame, x, y)))
        && [rect.left - 3, rect.right + 2]
            .iter()
            .any(|&x| varied(rect.top, rect.bottom, &|y| rgb(frame, x, y)))
}

/// Median colour of a two-pixel ring just outside `rect`.
pub(crate) fn ring_median(frame: &RgbaFrame, rect: PixelRect) -> Option<[u8; 3]> {
    let mut channels: [Vec<u8>; 3] = Default::default();
    let mut take = |x: i64, y: i64| {
        if let Some(pixel) = rgb(frame, x, y) {
            for (channel, value) in channels.iter_mut().zip(pixel) {
                channel.push(value);
            }
        }
    };
    for offset in 1..=2 {
        for x in (rect.left - offset)..(rect.right + offset) {
            take(x, rect.top - offset);
            take(x, rect.bottom - 1 + offset);
        }
        for y in (rect.top - offset + 1)..(rect.bottom - 1 + offset) {
            take(rect.left - offset, y);
            take(rect.right - 1 + offset, y);
        }
    }
    if channels[0].len() < 8 {
        return None;
    }
    Some(channels.map(|mut channel| {
        channel.sort_unstable();
        channel[channel.len() / 2]
    }))
}

/// A strip of observed background can separate adjacent lines even when
/// their OCR rectangles overlap. Keep the detector's boundaries when the
/// picture does not show a gap across both lines.
pub(crate) fn background_gap_between_lines(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
) -> Option<i64> {
    let window = PixelRect {
        left: above.left.min(below.left),
        top: above.top,
        right: above.right.max(below.right),
        bottom: below.bottom,
    };
    if window.clip(i64::from(frame.rect.width), i64::from(frame.rect.height)) != window {
        return None;
    }
    let background = ring_median(frame, window)?;
    let first = below.top.max(above.top + above.height() / 2);
    let last = above.bottom.min(below.top + below.height() / 2);
    let plain_gap = (first..=last)
        .filter(|&y| {
            (window.left..window.right).all(|x| {
                rgb(frame, x, y)
                    .is_some_and(|pixel| distance(pixel, background) <= PLAIN_BACKGROUND)
            })
        })
        .min_by_key(|&y| (2 * y - above.bottom - below.top).abs());
    let gap = plain_gap.or_else(|| {
        // A descender can end on the row immediately above an unrelated
        // ascender. Accept their shared boundary only if no ink crosses it
        // and one side is sparse enough to be the fringe of a line.
        let ink = |x, y| {
            rgb(frame, x, y).is_some_and(|pixel| distance(pixel, background) > PLAIN_BACKGROUND)
        };
        (first..=last)
            .filter(|&y| {
                let span = window.left..window.right;
                let above_ink = span.clone().filter(|&x| ink(x, y - 1)).count();
                let below_ink = span.clone().filter(|&x| ink(x, y)).count();
                above_ink.min(below_ink) <= (window.width() / 20).max(1) as usize
                    && !span.clone().any(|x| {
                        ink(x, y - 1)
                            && ((x - 1).max(window.left)..=(x + 1).min(window.right - 1))
                                .any(|next| ink(next, y))
                    })
            })
            .min_by_key(|&y| (2 * y - above.bottom - below.top).abs())
    })?;
    let has_text = |rect: PixelRect, top, bottom| {
        (top..bottom).any(|y| {
            (rect.left..rect.right).any(|x| {
                rgb(frame, x, y)
                    .is_some_and(|pixel| distance(pixel, background) >= MIN_TEXT_CONTRAST)
            })
        })
    };
    (has_text(above, above.top, gap) && has_text(below, gap, below.bottom)).then_some(gap)
}

fn overlapping_line_section(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
) -> Option<PixelRect> {
    let (left, right) = (above.left.max(below.left), above.right.min(below.right));
    let width = right - left;
    let overlap = above.bottom - below.top;
    if above.top >= below.top
        || above.bottom >= below.bottom
        || !(8..=80).contains(&above.height())
        || !(8..=80).contains(&below.height())
        || width < 8
        || width * 2 < above.width().min(below.width())
        || overlap < 2
        || overlap * 2 > above.height().min(below.height())
    {
        return None;
    }
    let section = PixelRect {
        left,
        top: above.top,
        right,
        bottom: below.bottom,
    };
    (section.clip(i64::from(frame.rect.width), i64::from(frame.rect.height)) == section)
        .then_some(section)
}

/// Ink from an upper line can run into the padding of a lower OCR box. Only
/// reclaim strokes connected to the upper line, before a visibly pale row.
/// The pale row itself and marks without evidence of ownership stay protected.
pub(crate) fn upper_ink_inside_lower_padding(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
    ends_with_period: bool,
) -> Option<Vec<PixelRect>> {
    let section = overlapping_line_section(frame, above, below)?;
    let (left, right, width) = (section.left, section.right, section.width());
    let background = ring_median(frame, section)?;
    let contrast = |x, y| rgb(frame, x, y).map_or(u8::MAX, |pixel| distance(pixel, background));
    let split = (below.top + 1..=above.bottom).find(|&y| {
        (left..right).all(|x| contrast(x, y) <= PALE_BOUNDARY_CONTRAST)
            && (left..right)
                .filter(|&x| contrast(x, y) > PLAIN_BACKGROUND)
                .count()
                <= (width / 16).max(1) as usize
    })?;
    if !(split + 1..below.bottom).any(|y| {
        (left..right)
            .filter(|&x| contrast(x, y) >= MIN_TEXT_CONTRAST)
            .count()
            >= 3
    }) {
        return None;
    }

    let first = below.top - 1;
    let mut linked = (left..right)
        .filter(|&x| contrast(x, first) > PLAIN_BACKGROUND)
        .collect::<Vec<_>>();
    let mut owned = Vec::new();
    for y in below.top..split {
        // Only strokes connected to the previous row can be moved out of
        // protection. Expand along a contiguous run on this row as needed.
        let mut next = Vec::new();
        let mut x = left;
        while x < right {
            if contrast(x, y) <= PLAIN_BACKGROUND {
                x += 1;
                continue;
            }
            let start = x;
            while x < right && contrast(x, y) > PLAIN_BACKGROUND {
                x += 1;
            }
            let final_period = ends_with_period
                && y == below.top
                && x - start <= 3
                && (0..=2).contains(&(above.right - x))
                && linked
                    .last()
                    .is_some_and(|last| (1..=3).contains(&(start - last)));
            if final_period
                || linked
                    .iter()
                    .any(|&previous| (start - 1..=x).contains(&previous))
            {
                next.extend(start..x);
                owned.push(PixelRect {
                    left: start,
                    top: y,
                    right: x,
                    bottom: y + 1,
                });
            }
        }
        if next.is_empty() {
            break;
        }
        linked = next;
    }
    if let Some(ink) = upper_ink_at_pale_seam(frame, above, below, section, split, background) {
        owned.extend(ink);
    }
    Some(owned)
}

/// Reclaim the weak edges of connected upper glyphs where the shared padding
/// ends in a sparse, pale seam across both lines. Never extend the rectangular
/// mask or lift protection at the seam itself, below it or outside the overlap.
fn upper_ink_at_pale_seam(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
    section: PixelRect,
    split: i64,
    background: [u8; 3],
) -> Option<Vec<PixelRect>> {
    let contrast = |x, y| rgb(frame, x, y).map(|pixel| distance(pixel, background));
    let left = above.left.min(below.left);
    let right = above.right.max(below.right);
    let mut fringe = 0;
    for x in left..right {
        let pixel = contrast(x, split)?;
        if pixel > PALE_BOUNDARY_CONTRAST {
            return None;
        }
        fringe += i64::from(pixel > PLAIN_BACKGROUND);
    }
    if fringe == 0
        || fringe > ((right - left) / 16).max(1)
        || (section.left..section.right)
            .filter(|&x| contrast(x, split + 1).is_some_and(|value| value >= MIN_TEXT_CONTRAST))
            .take(3)
            .count()
            < 3
    {
        return None;
    }

    // One strong anchor row above the protected box. Excluding the pale
    // seam from the walk prevents connecting onward to a lower-line glyph.
    let top = below.top - 1;
    let width = section.width() as usize;
    let height = (split - top) as usize;
    let mut pixels = Vec::with_capacity(width * height);
    for y in top..split {
        let mut plain = 0;
        for x in section.left..section.right {
            let pixel = contrast(x, y)?;
            plain += usize::from(pixel == 0);
            pixels.push(pixel);
        }
        if plain * 3 < width {
            return None;
        }
    }

    let mut pending = Vec::new();
    let mut component = Vec::new();
    let mut owned = Vec::new();
    for seed in 1..width - 1 {
        if pixels[seed] < MIN_TEXT_CONTRAST {
            continue;
        }
        pending.push(seed);
        pixels[seed] = 0;
        component.clear();
        let (mut left, mut right) = (seed, seed);
        while let Some(pixel) = pending.pop() {
            let (x, y) = (pixel % width, pixel / width);
            left = left.min(x);
            right = right.max(x);
            if y > 0 {
                component.push(pixel);
            }
            for ny in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let next = ny * width + nx;
                    if pixels[next] != 0 {
                        pixels[next] = 0;
                        pending.push(next);
                    }
                }
            }
        }
        if left > 0 && right + 1 < width && right - left < above.height() as usize {
            owned.extend(component.iter().map(|&pixel| {
                let x = section.left + (pixel % width) as i64;
                let y = top + (pixel / width) as i64;
                PixelRect {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                }
            }));
        }
    }
    Some(owned)
}

/// Trace lower glyphs into the kept line's padding. Components connected
/// to the upper line or continuing outside the shared width stay protected.
pub(crate) fn lower_ink_inside_upper_padding(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
) -> Option<Vec<PixelRect>> {
    anchored_overlap_ink(frame, above, below, InkAnchor::Below)
}

#[derive(Clone, Copy)]
pub(crate) enum InkAnchor {
    Above,
    Below,
}

pub(crate) fn anchored_overlap_ink(
    frame: &RgbaFrame,
    above: PixelRect,
    below: PixelRect,
    anchor: InkAnchor,
) -> Option<Vec<PixelRect>> {
    let section = overlapping_line_section(frame, above, below)?;
    if above.width() < above.height() || below.width() < below.height() {
        return None;
    }
    let strip = PixelRect {
        left: section.left - 1,
        right: section.right + 1,
        top: below.top
            - if matches!(anchor, InkAnchor::Above) {
                2
            } else {
                1
            },
        bottom: above.bottom
            + if matches!(anchor, InkAnchor::Below) {
                2
            } else {
                1
            },
    };
    if strip.clip(i64::from(frame.rect.width), i64::from(frame.rect.height)) != strip {
        return None;
    }
    let background = ring_median(frame, section)?;
    let width = strip.width() as usize;
    let height = strip.height() as usize;
    let capture_y = |row: usize| match anchor {
        InkAnchor::Below => strip.top + row as i64,
        InkAnchor::Above => strip.bottom - 1 - row as i64,
    };
    let glyph_height = match anchor {
        InkAnchor::Below => below.height(),
        InkAnchor::Above => above.height(),
    };
    let mut contrast = Vec::with_capacity(width * height);
    for row in 0..height {
        let y = capture_y(row);
        for x in strip.left..strip.right {
            contrast.push(distance(rgb(frame, x, y)?, background));
        }
    }
    let overlap = (above.bottom - below.top) as usize;
    let sparse_limit = match anchor {
        InkAnchor::Above => width / 16, // same sparse fringe as the upper-stroke check
        InkAnchor::Below => width / 20,
    };
    if !contrast
        .chunks_exact(width)
        .skip(1)
        .take(overlap)
        .any(|row| {
            row.iter()
                .filter(|&&pixel| pixel > PLAIN_BACKGROUND)
                .count()
                <= sparse_limit.max(1)
        })
    {
        return None;
    }
    let mut pending = Vec::new();
    let mut component = Vec::new();
    let mut owned = Vec::new();
    for x in 1..width - 1 {
        // Anchor at a strong pixel two rows inside the line being replaced.
        let start = (height - 1) * width + x;
        if contrast[start] < MIN_TEXT_CONTRAST {
            continue;
        }
        pending.push(start);
        contrast[start] = 0;
        component.clear();
        let (mut left, mut right) = (x, x);
        let mut touches_border = false;
        while let Some(pixel) = pending.pop() {
            let (x, y) = (pixel % width, pixel / width);
            touches_border |= y == 0 || x == 0 || x == width - 1;
            left = left.min(x);
            right = right.max(x);
            if (1..=overlap).contains(&y) {
                component.push(pixel);
            }
            for ny in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let next = ny * width + nx;
                    if contrast[next] > PLAIN_BACKGROUND {
                        contrast[next] = 0;
                        pending.push(next);
                    }
                }
            }
        }
        if !touches_border && right - left < glyph_height as usize {
            owned.extend(component.iter().map(|&pixel| {
                let x = strip.left + (pixel % width) as i64;
                let y = capture_y(pixel / width);
                PixelRect {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                }
            }));
        }
    }
    Some(owned)
}

/// How the text inside `rect` is drawn. `reach` bounds how far left and right
/// marks outside the box may be claimed, so a neighbouring row never is.
pub(crate) fn glyph_metrics(
    frame: &RgbaFrame,
    rect: PixelRect,
    reach: (i64, i64),
) -> Option<GlyphMetrics> {
    measure_glyphs(frame, rect, reach, false)
}

pub(crate) fn single_line_glyph_metrics(
    frame: &RgbaFrame,
    rect: PixelRect,
    reach: (i64, i64),
) -> Option<GlyphMetrics> {
    measure_glyphs(frame, rect, reach, true)
}

/// Verify a horizontal word inside a slightly skewed OCR box. Separate it
/// from neighbouring rows before measuring its baseline and room to the right.
pub(crate) fn horizontal_word_band(frame: &RgbaFrame, rect: PixelRect) -> Option<PixelRect> {
    if !(8..=64).contains(&rect.height())
        || rect.width() < rect.height()
        || rect.clip(i64::from(frame.rect.width), i64::from(frame.rect.height)) != rect
    {
        return None;
    }
    let background = ring_median(frame, rect)?;
    let contrast = |x, y| rgb(frame, x, y).map_or(u8::MAX, |p| distance(p, background));
    let is_separator = |&y: &i64| {
        let mut fringe = 0;
        (rect.left..rect.right).all(|x| {
            let delta = contrast(x, y);
            fringe += i64::from(delta > PLAIN_BACKGROUND);
            delta <= 24 && fringe <= rect.width() / 8
        })
    };
    let centre = rect.top + rect.height() / 2;
    let top = (rect.top..=centre).rev().find(is_separator)? + 1;
    let bottom = (centre..rect.bottom).find(is_separator)?;
    if bottom - top < 6 {
        return None;
    }
    // The outer thirds independently reach the same last strong ink row.
    let third = rect.width() / 3;
    let last_ink = |left| {
        (top..bottom).rev().find(|&y| {
            (left..left + third)
                .filter(|&x| contrast(x, y) >= MIN_TEXT_CONTRAST)
                .take(2)
                .count()
                == 2
        })
    };
    let baseline = last_ink(rect.left)?;
    (baseline == last_ink(rect.right - third)? && baseline + 1 == bottom).then_some(PixelRect {
        top,
        bottom: bottom + 1,
        ..rect
    })
}

/// The standard word-space scan includes a row above and below the glyphs.
/// A confirmed horizontal word can also use observed space inside its band.
pub(crate) fn verified_word_right(
    frame: &RgbaFrame,
    band: PixelRect,
    measured_right: i64,
    requested_right: i64,
    background: [u8; 3],
) -> i64 {
    if requested_right > measured_right
        && requested_right <= band.right + 2 * band.width()
        && is_plain_background(
            frame,
            PixelRect {
                left: measured_right,
                right: requested_right,
                ..band
            },
            background,
        )
    {
        requested_right
    } else {
        measured_right
    }
}

fn measure_glyphs(
    frame: &RgbaFrame,
    rect: PixelRect,
    reach: (i64, i64),
    single_line: bool,
) -> Option<GlyphMetrics> {
    let (width, height) = (i64::from(frame.rect.width), i64::from(frame.rect.height));
    let rect = rect.clip(width, height);
    if rect.is_empty() {
        return None;
    }
    let background = ring_median(frame, rect)?;
    let mut distances = Vec::with_capacity((rect.width() * rect.height()) as usize);
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            distances.push(distance(rgb(frame, x, y)?, background));
        }
    }
    distances.sort_unstable();
    let strong = distances[(distances.len() - 1) * 95 / 100];
    if strong < MIN_TEXT_CONTRAST {
        return None;
    }
    let mut total = [0_u64; 3];
    let mut count = 0_u64;
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            let pixel = rgb(frame, x, y)?;
            if u16::from(distance(pixel, background)) * 5 >= u16::from(strong) * 4 {
                for (sum, value) in total.iter_mut().zip(pixel) {
                    *sum += u64::from(value);
                }
                count += 1;
            }
        }
    }
    let ink = total.map(|sum| (sum / count.max(1)) as u8);
    let separation = u16::from(distance(ink, background));
    // An ink pixel is nearer the text colour than the background and clearly
    // off the background, so anti-aliased edges count and texture does not.
    let is_ink = |x: i64, y: i64| {
        rgb(frame, x, y).is_some_and(|pixel| {
            let from_background = distance(pixel, background);
            from_background > distance(pixel, ink)
                && u16::from(from_background) * 5 >= separation * 2
        })
    };

    let row_minimum = (rect.width() / 80).max(2);
    let counts = (rect.top..rect.bottom)
        .map(|y| (rect.left..rect.right).filter(|&x| is_ink(x, y)).count() as i64)
        .collect::<Vec<_>>();
    let row_at = |index: usize| rect.top + index as i64;
    let rows = (0..counts.len())
        .filter(|&index| counts[index] >= row_minimum)
        .collect::<Vec<_>>();
    let (mut top, mut bottom) = (row_at(*rows.first()?), row_at(*rows.last()?) + 1);
    let core =
        densest_band(&counts, row_minimum).map(|(first, end)| (row_at(first), row_at(end)))?;
    // Gaps are judged against the core (capital or x-height): the full
    // extent can include speckle of a busy background.
    let letter_height = core.1 - core.0;
    let column_minimum = if bottom - top >= 8 { 2 } else { 1 };
    let ink_column = |x: i64, top: i64, bottom: i64| {
        (top..bottom).filter(|&y| is_ink(x, y)).count() as i64 >= column_minimum
    };
    let inside = (rect.left..rect.right)
        .filter(|&x| ink_column(x, top, bottom))
        .collect::<Vec<_>>();
    let (mut left, mut right) = (*inside.first()?, *inside.last()? + 1);

    // Descenders, accents and underlines the box cut off: rows just above
    // or below it that still hold ink across the text's columns.
    let row_has_ink = |y: i64| y >= 0 && y < height && (left..right).any(|x| is_ink(x, y));
    let (rise, drop) = ((letter_height / 4).max(2), (letter_height * 2 / 5).max(2));
    if top == rect.top {
        while top > rect.top - rise && row_has_ink(top - 1) {
            top -= 1;
        }
    }
    if bottom == rect.bottom {
        while bottom < rect.bottom + drop && row_has_ink(bottom) {
            bottom += 1;
        }
    }
    let glyph_height = bottom - top;

    // Marks beside the box: walk outwards while the gaps stay letter-sized.
    let mut band_top = (top - glyph_height / 10).max(0);
    let mut band_bottom = (bottom + glyph_height / 10).min(height);
    if single_line && glyph_height >= 2 * letter_height {
        // A detector's padding can include the tails of the lines above
        // and below. Judge horizontal continuation around this line's core.
        let fringe = (letter_height / 3).clamp(2, 4);
        band_top = band_top.max(core.0 - fringe);
        band_bottom = band_bottom.min(core.1 + fringe);
    }
    // A mark belongs to the text while the gap to it is no wider than the
    // text's own spacing between letters (the wider gaps inside the box are
    // the few word spaces), and never wider than a letter is tall.
    let mut inner_gaps = Vec::new();
    let mut run = 0_i64;
    for x in left..right {
        if ink_column(x, top, bottom) {
            if run > 0 {
                inner_gaps.push(run);
            }
            run = 0;
        } else {
            run += 1;
        }
    }
    inner_gaps.sort_unstable();
    let letter_gap = inner_gaps
        .get(inner_gaps.len() * 3 / 4)
        .copied()
        .unwrap_or(0);
    let largest_gap = (letter_gap + 1).max(3).min(letter_height.max(3));
    let outer_left = (rect.left - letter_height).max(reach.0).max(0);
    let mut gap = 0;
    for x in (outer_left..rect.left).rev() {
        if ink_column(x, band_top, band_bottom) {
            left = x;
            gap = 0;
        } else {
            gap += 1;
            if gap > largest_gap {
                break;
            }
        }
    }
    let outer_right = (rect.right + letter_height).min(reach.1).min(width);
    gap = 0;
    for x in rect.right..outer_right {
        if ink_column(x, band_top, band_bottom) {
            right = x + 1;
            gap = 0;
        } else {
            gap += 1;
            if gap > largest_gap {
                break;
            }
        }
    }
    let lookout = letter_height * 2;
    let next_left = ((left - lookout).max(reach.0).max(0)..left)
        .rev()
        .find(|&x| ink_column(x, band_top, band_bottom));
    let next_right = (right..(right + lookout).min(reach.1).min(width))
        .find(|&x| ink_column(x, band_top, band_bottom));
    // A button's or panel's edge beside the text is a rule, not more text:
    // at most three columns, inked over the whole line, then nothing.
    let rule_right = next_right.filter(|&first| {
        let solid = |x: i64| {
            let rows = band_bottom - band_top;
            (band_top..band_bottom).filter(|&y| is_ink(x, y)).count() as i64 * 10 >= rows * 9
        };
        let columns = (first..first + 4).take_while(|&x| solid(x)).count() as i64;
        (1..=3).contains(&columns)
            && !(first + columns..first + columns + 3).any(|x| ink_column(x, band_top, band_bottom))
    });
    let next_right = next_right.filter(|_| rule_right.is_none());
    let continues = (next_left.is_some(), next_right.is_some());
    let reaches_left_probe = left == outer_left && next_left == Some(outer_left - 1);
    // Stay clear of text that continues the line, so the margin around the
    // rebuilt area never clips its first glyph; speckle in the gap must not
    // carry the extent up to it.
    let (inner_left, inner_right) = (*inside.first()?, *inside.last()? + 1);
    if let Some(next) = next_right {
        right = right.min(next - CONTINUATION_CLEARANCE).max(inner_right);
    }
    if let Some(next) = next_left {
        left = left.max(next + 1 + CONTINUATION_CLEARANCE).min(inner_left);
    }
    // Large graphics can enter the margin where we normally pick up a
    // detached quote. An unbroken object extending beyond both the lateral
    // probe and the glyph height is not part of a name across a blank gap.
    let repair_left_limit = if single_line
        && inner_left - rect.left > largest_gap
        && reaches_left_probe
        && outer_left < rect.left
        && [top - 1, bottom].into_iter().zip([-1, 1]).any(|(y, step)| {
            (0..(letter_height / 2).max(2)).all(|dy| is_ink(outer_left, y + dy * step))
        }) {
        // Leave a full five-pixel side_sample of observed paper before
        // the fill. A pale antialiased edge is not evidence of empty space.
        const SAMPLE_WIDTH: i64 = 5;
        (rect.left..=inner_left - SAMPLE_WIDTH)
            .find(|&start| {
                (start..start + SAMPLE_WIDTH).all(|x| {
                    (rect.top.min(top) - 2..rect.bottom.max(bottom) + 2)
                        .all(|y| rgb(frame, x, y) == Some(background))
                })
            })
            .map(|start| start + SAMPLE_WIDTH)
    } else {
        None
    };
    if repair_left_limit.is_some() {
        left = inner_left;
    }

    // Plain background beyond the text, skipping the last glyph's soft edge;
    // at most twice the text's width.
    let mut free_right = right;
    if !continues.1 {
        let limit = reach
            .1
            .min(width)
            .min(right + 2 * (right - left))
            .min(rule_right.map_or(i64::MAX, |rule| rule - 2));
        // The caption beside a confirmed graphic can end in punctuation too
        // small for ink_column. Its own OCR box will already be repaired.
        // Beyond that box, check the whole caption height for other artwork.
        let scan_past_box =
            repair_left_limit.is_some() && right + 2 < rect.right && rect.right < limit;
        let (mut x, scan_top, scan_bottom) = if scan_past_box {
            (
                rect.right,
                band_top.min(rect.top),
                band_bottom.max(rect.bottom),
            )
        } else {
            (right + 2, band_top, band_bottom)
        };
        let plain = |x: i64| {
            (scan_top..scan_bottom).all(|y| {
                rgb(frame, x, y)
                    .is_some_and(|pixel| distance(pixel, background) <= PLAIN_BACKGROUND)
            })
        };
        // The arm of an "r" can end one or two thin columns later still. A
        // border fills its column from top to bottom, a letter's tip does not,
        // and there is no gap between the tip and the letter.
        let thin = |x: i64| {
            let marked = (scan_top..scan_bottom)
                .filter(|&y| {
                    rgb(frame, x, y)
                        .is_none_or(|pixel| distance(pixel, background) > PLAIN_BACKGROUND)
                })
                .count() as i64;
            marked * 3 <= scan_bottom - scan_top
        };
        if let Some(start) = (x..limit.min(x + 3)).find(|&x| plain(x))
            && (x..start).all(thin)
            && !(right..start).any(plain)
        {
            x = start;
        }
        while x < limit && plain(x) {
            x += 1;
        }
        // Whatever ended the plain run (an edge, an icon) keeps a gap.
        let end = if x < limit { x - 2 } else { x };
        if end > right {
            free_right = end;
        }
    }

    // Stroke width over solid ink only: anti-aliasing widens every stem by
    // a pixel or two, which would make regular text read as bold.
    let is_solid = |x: i64, y: i64| {
        rgb(frame, x, y).is_some_and(|pixel| {
            let from_background = u16::from(distance(pixel, background));
            from_background * 10 >= separation * 7
                && distance(pixel, ink) < distance(pixel, background)
        })
    };
    let mut runs = Vec::new();
    for y in core.0..core.1 {
        let mut run = 0_u32;
        for x in left..=right {
            if x < right && is_solid(x, y) {
                run += 1;
            } else if run > 0 {
                runs.push(run);
                run = 0;
            }
        }
    }
    runs.sort_unstable();
    let stroke = runs.get(runs.len() / 2).copied().unwrap_or(1) as f32;

    Some(GlyphMetrics {
        ink,
        background,
        repair_left_limit,
        extent: PixelRect {
            left,
            top,
            right,
            bottom,
        },
        stroke,
        continues,
        core,
        free_right,
    })
}

/// The longest run of rows holding at least 35% of the fullest row's ink,
/// bridging single thinner rows (a serif, a crossbar gap).
fn densest_band(counts: &[i64], minimum: i64) -> Option<(usize, usize)> {
    let fullest = counts.iter().copied().max()?;
    let threshold = minimum.max((fullest * 35 + 99) / 100);
    let dense = |index: usize| counts.get(index).is_some_and(|&count| count >= threshold);
    let mut best: Option<(usize, usize)> = None;
    let mut index = 0;
    while index < counts.len() {
        if !dense(index) {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index + 1;
        while dense(end) || dense(end + 1) {
            end += if dense(end) { 1 } else { 2 };
        }
        if best.is_none_or(|(first, last)| end - start > last - first) {
            best = Some((start, end));
        }
        index = end;
    }
    best
}

/// The capture as packed RGBA, with every `region` filled from the
/// background around it. Pixels inside `protected` (text that stays) are
/// never painted over.
#[cfg(test)]
pub(crate) fn repaired_pixels(
    frame: &RgbaFrame,
    regions: &[PixelRect],
    protected: &[PixelRect],
) -> Vec<u8> {
    repaired_pixels_with_sampling_exclusions(frame, regions, protected, &[]).0
}

/// Extra exclusions affect background sampling only. Unlike `protected`,
/// they do not preserve pixels inside a replacement region. False means a
/// region had no observed background; that region retains its source pixels.
pub(crate) fn repaired_pixels_with_sampling_exclusions(
    frame: &RgbaFrame,
    regions: &[PixelRect],
    protected: &[PixelRect],
    sampling_exclusions: &[PixelRect],
) -> (Vec<u8>, bool) {
    repaired_pixels_with_owned_overlap(frame, regions, protected, sampling_exclusions, &[])
}

pub(crate) fn repaired_pixels_with_owned_overlap(
    frame: &RgbaFrame,
    regions: &[PixelRect],
    protected: &[PixelRect],
    sampling_exclusions: &[PixelRect],
    owned_overlap: &[PixelRect],
) -> (Vec<u8>, bool) {
    let (width, height) = (i64::from(frame.rect.width), i64::from(frame.rect.height));
    let row_bytes = width as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    for row in frame
        .pixels
        .chunks(frame.stride as usize)
        .take(height as usize)
    {
        pixels.extend_from_slice(&row[..row_bytes.min(row.len())]);
    }
    let mut masked = vec![false; (width * height) as usize];
    let regions = regions
        .iter()
        .map(|region| region.clip(width, height))
        .filter(|region| !region.is_empty())
        .collect::<Vec<_>>();
    for region in &regions {
        for y in region.top..region.bottom {
            masked[(y * width + region.left) as usize..(y * width + region.right) as usize]
                .fill(true);
        }
    }
    // Background is sampled past every text box, replaced or kept; only
    // the replaced text is painted over.
    let mut blocked = masked.clone();
    for kept in protected {
        let kept = kept.clip(width, height);
        for y in kept.top..kept.bottom {
            let row = (y * width + kept.left) as usize..(y * width + kept.right) as usize;
            masked[row.clone()].fill(false);
            blocked[row].fill(true);
        }
    }
    // A verified piece of a neighbouring glyph may be inside the padding of one
    // kept box. Do not uncover any pixel independently protected twice.
    let inside = |rect: &PixelRect, x, y| {
        (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
    };
    for owned in owned_overlap.iter().map(|rect| rect.clip(width, height)) {
        for y in owned.top..owned.bottom {
            for x in owned.left..owned.right {
                if protected
                    .iter()
                    .filter(|kept| inside(kept, x, y))
                    .take(2)
                    .count()
                    == 1
                    && regions.iter().any(|region| inside(region, x, y))
                {
                    masked[(y * width + x) as usize] = true;
                }
            }
        }
    }
    for excluded in sampling_exclusions {
        let excluded = excluded.clip(width, height);
        if excluded.is_empty() {
            continue;
        }
        for y in excluded.top..excluded.bottom {
            blocked[(y * width + excluded.left) as usize..(y * width + excluded.right) as usize]
                .fill(true);
        }
    }
    let mut complete = true;
    for region in &regions {
        complete &= fill_region(frame, &masked, &blocked, *region, &mut pixels);
    }
    // Restore evidenced rules after all fills so an overlapping repair
    // cannot smooth the line back into the surrounding background.
    for region in regions {
        restore_straight_dividers(frame, &masked, &blocked, region, true, &mut pixels);
        restore_straight_dividers(frame, &masked, &blocked, region, false, &mut pixels);
    }
    (pixels, complete)
}

/// A narrow rule must continue on both sides of a mask. Paint the missing
/// segment from those two samples; pixels inside the mask can include glyphs.
fn restore_straight_dividers(
    frame: &RgbaFrame,
    masked: &[bool],
    blocked: &[bool],
    region: PixelRect,
    vertical: bool,
    pixels: &mut [u8],
) {
    const SUPPORT_DEPTH: i64 = 5;
    const MAX_RULE_WIDTH: i64 = 3;
    const COLOR_TOLERANCE: u8 = 8;
    const EDGE_CONTRAST: u8 = 12;

    let width = i64::from(frame.rect.width);
    let height = i64::from(frame.rect.height);
    let (start, end, before, after) = if vertical {
        (region.left, region.right, region.top - 1, region.bottom)
    } else {
        (region.top, region.bottom, region.left - 1, region.right)
    };
    let extent = if vertical { height } else { width };
    if before + 1 < SUPPORT_DEPTH || after + SUPPORT_DEPTH > extent {
        return;
    }
    let coordinates = |across, along| {
        if vertical {
            (across, along)
        } else {
            (along, across)
        }
    };
    let sample = |across, along| {
        let (x, y) = coordinates(across, along);
        if !(0..width).contains(&x)
            || !(0..height).contains(&y)
            || blocked[(y * width + x) as usize]
        {
            return None;
        }
        rgb(frame, x, y)
    };
    for across in start..end {
        let (Some(first), Some(last)) = (sample(across, before), sample(across, after)) else {
            continue;
        };
        if distance(first, last) > COLOR_TOLERANCE
            || sample(across - 1, before).is_none_or(|left| distance(left, first) < EDGE_CONTRAST)
            || sample(across - 1, after).is_none_or(|left| distance(left, last) < EDGE_CONTRAST)
        {
            continue;
        }
        let Some(thickness) = (1..=MAX_RULE_WIDTH).find(|&offset| {
            sample(across + offset, before)
                .is_some_and(|right| distance(right, first) >= EDGE_CONTRAST)
                && sample(across + offset, after)
                    .is_some_and(|right| distance(right, last) >= EDGE_CONTRAST)
        }) else {
            continue;
        };
        let supports = |edge, step, color| {
            (0..SUPPORT_DEPTH).all(|depth| {
                let along = edge + step * depth;
                (across..across + thickness).all(|column| {
                    sample(column, along)
                        .is_some_and(|value| distance(value, color) <= COLOR_TOLERANCE)
                }) && [across - 1, across + thickness].into_iter().all(|column| {
                    sample(column, along)
                        .is_some_and(|value| distance(value, color) >= EDGE_CONTRAST)
                })
            })
        };
        if !supports(before, -1, first) || !supports(after, 1, last) {
            continue;
        }
        for column in across..(across + thickness).min(end) {
            let (Some(top), Some(bottom)) = (sample(column, before), sample(column, after)) else {
                continue;
            };
            for along in before + 1..after {
                let (x, y) = coordinates(column, along);
                let index = (y * width + x) as usize;
                if !masked[index] {
                    continue;
                }
                let ratio = (along - before) as f32 / (after - before) as f32;
                let offset = index * 4;
                for channel in 0..3 {
                    pixels[offset + channel] = (f32::from(top[channel]) * (1.0 - ratio)
                        + f32::from(bottom[channel]) * ratio)
                        .round() as u8;
                }
                pixels[offset + 3] = 255;
            }
        }
    }
}

type Side = Option<Vec<[f32; 3]>>;

/// Median of up to five background pixels found by walking from `(x, y)` in
/// direction `step`, past any text. The median ignores a thin border line
/// or a stray glyph edge next to the region.
fn side_sample(
    frame: &RgbaFrame,
    blocked: &[bool],
    (mut x, mut y): (i64, i64),
    step: (i64, i64),
    reach: i64,
) -> Option<[f32; 3]> {
    let width = i64::from(frame.rect.width);
    let height = i64::from(frame.rect.height);
    let inside = |x: i64, y: i64| x >= 0 && y >= 0 && x < width && y < height;
    let mut walked = 0;
    while inside(x, y) && blocked[(y * width + x) as usize] {
        x += step.0;
        y += step.1;
        walked += 1;
        if walked > reach {
            return None;
        }
    }
    let mut channels: [Vec<u8>; 3] = Default::default();
    for _ in 0..5 {
        if !inside(x, y) || blocked[(y * width + x) as usize] {
            break;
        }
        let pixel = rgb(frame, x, y)?;
        for (channel, value) in channels.iter_mut().zip(pixel) {
            channel.push(value);
        }
        x += step.0;
        y += step.1;
    }
    if channels[0].is_empty() {
        return None;
    }
    Some(channels.map(|mut channel| {
        channel.sort_unstable();
        f32::from(channel[channel.len() / 2])
    }))
}

/// Smooths one side of a region and closes its gaps from the nearest
/// sample; `None` when the side has no background at all (an image edge).
/// A median first, so an icon or a bright speck beside the text, narrower
/// than the window, does not bleed into the fill; then a box blur.
fn smoothed(samples: &[Option<[f32; 3]>], radius: usize) -> Side {
    if samples.iter().all(Option::is_none) {
        return None;
    }
    let window = |index: usize, radius: usize| {
        index.saturating_sub(radius)..(index + radius + 1).min(samples.len())
    };
    let medians = (0..samples.len())
        .map(|index| {
            let mut channels: [Vec<f32>; 3] = Default::default();
            for sample in samples[window(index, radius)].iter().flatten() {
                for (channel, value) in channels.iter_mut().zip(sample) {
                    channel.push(*value);
                }
            }
            (!channels[0].is_empty()).then(|| {
                channels.map(|mut channel| {
                    channel.sort_unstable_by(f32::total_cmp);
                    channel[channel.len() / 2]
                })
            })
        })
        .collect::<Vec<_>>();
    let mut out = Vec::with_capacity(samples.len());
    for index in 0..samples.len() {
        let mut sum = [0.0_f32; 3];
        let mut count = 0.0_f32;
        for sample in medians[window(index, (radius / 2).max(1))].iter().flatten() {
            for (total, value) in sum.iter_mut().zip(sample) {
                *total += value;
            }
            count += 1.0;
        }
        out.push((count > 0.0).then(|| sum.map(|total| total / count)));
    }
    let mut last = out.iter().flatten().next().copied();
    for value in &mut out {
        match value {
            Some(found) => last = Some(*found),
            None => *value = last,
        }
    }
    Some(out.into_iter().flatten().collect())
}

/// The typical spread of a side's raw samples around their smoothed values
/// (a median, so one bright object does not count), used as the grain of
/// the fill so it does not look flatter than its surroundings.
fn grain(raw: &[Option<[f32; 3]>], smooth: &Side) -> f32 {
    let Some(smooth) = smooth else {
        return 0.0;
    };
    let mut deviations = raw
        .iter()
        .zip(smooth)
        .filter_map(|(raw, smooth)| {
            raw.map(|raw| {
                raw.iter()
                    .zip(smooth)
                    .map(|(raw, smooth)| (raw - smooth).abs())
                    .sum::<f32>()
                    / 3.0
            })
        })
        .collect::<Vec<_>>();
    if deviations.is_empty() {
        return 0.0;
    }
    deviations.sort_unstable_by(f32::total_cmp);
    deviations[deviations.len() / 2]
}

fn noise(x: i64, y: i64) -> f32 {
    let mut hash = (x as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (y as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 32;
    (hash & 0xffff) as f32 / 32_767.5 - 1.0
}

/// The four sides of a region as sampled from the background, each `None`
/// where the background lies further away than `reach`.
struct Sides {
    raw: [Vec<Option<[f32; 3]>>; 4],
}

impl Sides {
    fn sample(frame: &RgbaFrame, blocked: &[bool], region: PixelRect, reach: i64) -> Self {
        Self {
            raw: [
                (region.left..region.right)
                    .map(|x| side_sample(frame, blocked, (x, region.top - 1), (0, -1), reach))
                    .collect(),
                (region.left..region.right)
                    .map(|x| side_sample(frame, blocked, (x, region.bottom), (0, 1), reach))
                    .collect(),
                (region.top..region.bottom)
                    .map(|y| side_sample(frame, blocked, (region.left - 1, y), (-1, 0), reach))
                    .collect(),
                (region.top..region.bottom)
                    .map(|y| side_sample(frame, blocked, (region.right, y), (1, 0), reach))
                    .collect(),
            ],
        }
    }

    fn is_empty(&self) -> bool {
        self.raw.iter().flatten().all(Option::is_none)
    }
}

/// A wide badge may end inside the OCR mask. Its background continues from
/// left to right on each scanline, while top and bottom can be the page.
fn horizontal_band_rows(
    frame: &RgbaFrame,
    region: PixelRect,
    masked: &[bool],
    blocked: &[bool],
    sides: &Sides,
) -> Vec<bool> {
    let width = i64::from(frame.rect.width);
    if region.left == 0 || region.right == width || region.width() < (2 * region.height()).max(16) {
        return Vec::new();
    }
    let [top, bottom, left, right] = &sides.raw;
    let midpoint = region.width() as usize / 2;
    let axial = [top[midpoint], bottom[midpoint]];
    let color = |sample: [f32; 3]| sample.map(|channel| channel as u8);
    if !left.iter().flatten().any(|side| {
        axial
            .iter()
            .flatten()
            .any(|other| distance(color(*side), color(*other)) >= 24)
    }) {
        return Vec::new();
    }
    let middle = region.left + region.width() / 2;
    let stride = (region.width() / 384).max(1) as usize;
    let evidence = (region.top..region.bottom)
        .map(|y| {
            let row = (y - region.top) as usize;
            let (left_color, right_color) = (color(left[row]?), color(right[row]?));
            if blocked[(y * width + region.left - 1) as usize]
                || blocked[(y * width + region.right) as usize]
                || distance(left_color, right_color) > 16
            {
                return None;
            }
            let reference = std::array::from_fn(|i| left_color[i].midpoint(right_color[i]));
            let mut majority = true;
            for half in [region.left..middle, middle..region.right] {
                let mut matches = 0;
                let mut total = 0;
                for x in half.step_by(stride) {
                    total += 1;
                    if masked[(y * width + x) as usize]
                        && rgb(frame, x, y).is_some_and(|p| distance(p, reference) <= 24)
                    {
                        matches += 1;
                    }
                }
                if matches * 4 < total {
                    return None;
                }
                majority &= matches * 2 >= total;
            }
            Some((reference, majority))
        })
        .collect::<Vec<_>>();
    // A thick glyph can cover most of one row. Require a majority of the
    // same background in both halves of this row or one within four pixels.
    evidence
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.is_some_and(|(reference, _)| {
                evidence[i.saturating_sub(4)..(i + 5).min(evidence.len())]
                    .iter()
                    .flatten()
                    .any(|(other, majority)| *majority && distance(reference, *other) <= 16)
            })
        })
        .collect()
}

/// Fills a region from its four sides, each weighted by the inverse of its
/// distance: between two opposite sides that is a straight blend, so
/// gradients and edges crossing the text continue through it. A side is
/// used only where the background is near; background found only beyond
/// other text (a row above, a title below) belongs to somewhere else, and
/// the nearer sides — usually left and right of a line — carry the fill.
fn fill_region(
    frame: &RgbaFrame,
    masked: &[bool],
    blocked: &[bool],
    region: PixelRect,
    pixels: &mut [u8],
) -> bool {
    let width = i64::from(frame.rect.width);
    let mut sides = Sides::sample(frame, blocked, region, (region.height() / 2).clamp(4, 24));
    if sides.is_empty() {
        sides = Sides::sample(frame, blocked, region, 96);
    }
    if sides.is_empty() {
        // Neighbouring lines can block every axial ray while clean corners
        // remain. Use only observed, unblocked pixels; never infer a colour
        // from the text being removed or silently replace it with black.
        let Some(background) = unblocked_background(frame, blocked) else {
            return false;
        };
        for y in region.top..region.bottom {
            for x in region.left..region.right {
                let at = (y * width + x) as usize;
                if masked[at] {
                    pixels[at * 4..at * 4 + 3].copy_from_slice(&background);
                    pixels[at * 4 + 3] = 255;
                }
            }
        }
        return true;
    }
    let across = (region.height() / 3).clamp(2, 16) as usize;
    let along = (region.height() / 8).clamp(1, 6) as usize;
    let [raw_top, raw_bottom, raw_left, raw_right] = &sides.raw;
    let top = smoothed(raw_top, across);
    let bottom = smoothed(raw_bottom, across);
    let left = smoothed(raw_left, along);
    let right = smoothed(raw_right, along);
    let grains = [
        grain(raw_top, &top),
        grain(raw_bottom, &bottom),
        grain(raw_left, &left),
        grain(raw_right, &right),
    ];
    let present = [&top, &bottom, &left, &right]
        .iter()
        .filter(|side| side.is_some())
        .count()
        .max(1) as f32;
    let amplitude = (grains.iter().sum::<f32>() / present).min(10.0);
    let band_rows = horizontal_band_rows(frame, region, masked, blocked, &sides);

    for y in region.top..region.bottom {
        let row = (y - region.top) as usize;
        let horizontal = band_rows.get(row).copied().unwrap_or(false);
        let (row_left, row_right) = if horizontal {
            (raw_left[row], raw_right[row])
        } else {
            (
                left.as_ref().map(|side| side[row]),
                right.as_ref().map(|side| side[row]),
            )
        };
        let row_top = top.as_ref().filter(|_| !horizontal);
        let row_bottom = bottom.as_ref().filter(|_| !horizontal);
        for x in region.left..region.right {
            if !masked[(y * width + x) as usize] {
                continue;
            }
            let column = (x - region.left) as usize;
            let candidates = [
                row_top.map(|side| (side[column], y - region.top + 1)),
                row_bottom.map(|side| (side[column], region.bottom - y)),
                row_left.map(|color| (color, x - region.left + 1)),
                row_right.map(|color| (color, region.right - x)),
            ];
            let mut sum = [0.0_f32; 3];
            let mut weights = 0.0_f32;
            for (color, distance) in candidates.into_iter().flatten() {
                let weight = 1.0 / distance.max(1) as f32;
                for (total, value) in sum.iter_mut().zip(color) {
                    *total += value * weight;
                }
                weights += weight;
            }
            if weights == 0.0 {
                continue;
            }
            let grain = noise(x, y) * amplitude;
            let offset = ((y * width + x) * 4) as usize;
            for (channel, total) in sum.iter().enumerate() {
                pixels[offset + channel] =
                    (total / weights + grain).round().clamp(0.0, 255.0) as u8;
            }
            pixels[offset + 3] = 255;
        }
    }
    true
}

fn unblocked_background(frame: &RgbaFrame, blocked: &[bool]) -> Option<[u8; 3]> {
    let mut channels: [Vec<u8>; 3] = Default::default();
    let stride = blocked.len().div_ceil(4096).max(1);
    let width = frame.rect.width as usize;
    for index in (0..blocked.len()).step_by(stride) {
        if !blocked[index]
            && let Some(pixel) = frame.pixel((index % width) as u32, (index / width) as u32)
        {
            for (channel, value) in channels.iter_mut().zip(pixel) {
                channel.push(value);
            }
        }
    }
    if channels[0].is_empty() {
        // A narrow clean margin can fall between the bounded sample points.
        let index = blocked.iter().position(|blocked| !blocked)?;
        let [r, g, b, _] = frame.pixel((index % width) as u32, (index / width) as u32)?;
        return Some([r, g, b]);
    }
    Some(channels.map(|mut values| {
        let middle = values.len() / 2;
        *values.select_nth_unstable(middle).1
    }))
}

#[cfg(test)]
mod tests {
    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::PhysicalRect;

    use super::{
        PixelRect, glyph_metrics, repaired_pixels, repaired_pixels_with_sampling_exclusions,
    };

    fn frame(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> RgbaFrame {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let [red, green, blue] = paint(x, y);
                pixels.extend_from_slice(&[red, green, blue, 255]);
            }
        }
        RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            width * 4,
            pixels,
        )
        .unwrap()
    }

    fn rect(left: i64, top: i64, right: i64, bottom: i64) -> PixelRect {
        PixelRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn word_extension_can_pass_a_faint_pixel_only_outside_the_verified_band() {
        let band = rect(32, 18, 82, 31);
        for (faint_y, expected) in [(17, 156), (18, 79), (30, 79)] {
            let image = frame(180, 52, |x, y| {
                if (x, y) == (81, faint_y) {
                    [236; 3]
                } else {
                    [255; 3]
                }
            });
            assert_eq!(
                super::verified_word_right(&image, band, 79, 156, [255; 3]),
                expected
            );
            assert_eq!(
                super::verified_word_right(&image, band, 79, 189, [255; 3]),
                79
            );
        }
    }

    #[test]
    fn horizontal_word_requires_matching_ink_baselines_and_visible_separators() {
        let bounds = rect(10, 13, 74, 38);
        for (right_shift, crossed, expected) in
            [(0, false, true), (2, false, false), (0, true, false)]
        {
            let image = frame(88, 54, |x, y| {
                let shift = if x > 48 { right_shift } else { 0 };
                if ((18..22).contains(&x) || (39..43).contains(&x) || (60..64).contains(&x))
                    && (20 + shift..30 + shift).contains(&y)
                    || (crossed && x == 48 && (13..38).contains(&y))
                {
                    [25; 3]
                } else {
                    [255; 3]
                }
            });
            assert_eq!(
                super::horizontal_word_band(&image, bounds),
                expected.then_some(rect(10, 20, 74, 31))
            );
        }
    }

    /// White strokes on a dark gradient: three 4 px stems 20 px tall at
    /// x 40.., 60.., 80.., plus a quote-like mark at x 26..30 left of the box.
    fn caption(x: u32, y: u32) -> [u8; 3] {
        let background = [20 + (y / 4) as u8, 30, 40];
        let stem = (40..44).contains(&x) || (60..64).contains(&x) || (80..84).contains(&x);
        let quote = (26..30).contains(&x) && (20..27).contains(&y);
        if ((20..40).contains(&y) && stem) || quote {
            [240, 236, 228]
        } else {
            background
        }
    }

    #[test]
    fn restores_dividers_from_both_sides_without_preserving_crossing_glyphs() {
        let background = [246, 247, 250];
        let divider = [148, 152, 160];
        let source = frame(84, 72, |x, y| {
            if (31..40).contains(&y) && (36..45).contains(&x) {
                [25, 27, 32]
            } else if x == 40 || y == 25 {
                divider
            } else {
                background
            }
        });
        let pixels = repaired_pixels(&source, &[rect(10, 21, 68, 48)], &[]);
        let pixel = |x: usize, y: usize| {
            let at = (y * 84 + x) * 4;
            &pixels[at..at + 3]
        };
        for y in 21..48 {
            assert_eq!(pixel(40, y), &divider, "vertical divider at {y}");
        }
        for x in 10..68 {
            assert_eq!(pixel(x, 25), &divider, "horizontal divider at {x}");
        }
        for x in [38, 39, 41, 42] {
            assert!(pixel(x, 35).iter().all(|channel| *channel >= 230));
        }
    }

    #[test]
    fn an_ink_stem_inside_the_mask_does_not_turn_into_a_divider() {
        let source = frame(84, 72, |x, y| {
            if x == 40 && (13..40).contains(&y) {
                [32, 34, 38]
            } else {
                [248, 248, 248]
            }
        });
        let pixels = repaired_pixels(&source, &[rect(10, 22, 68, 48)], &[]);
        let at = (31 * 84 + 40) * 4;
        assert!(pixels[at..at + 3].iter().all(|channel| *channel >= 225));
    }

    #[test]
    fn adjacent_rows_can_split_between_disconnected_ascenders_and_descenders() {
        let source = frame(112, 56, |x, y| {
            let upper = (16..26).contains(&y)
                && [20, 33, 45, 58]
                    .iter()
                    .any(|&start| (start..start + 3).contains(&x));
            let descender = (20..23).contains(&x) && (26..29).contains(&y);
            let ascender = (64..67).contains(&x) && (29..34).contains(&y);
            let lower = (34..44).contains(&y)
                && [30, 47, 64, 78]
                    .iter()
                    .any(|&start| (start..start + 3).contains(&x));
            if upper || descender || ascender || lower {
                [32; 3]
            } else {
                [255; 3]
            }
        });
        assert_eq!(
            super::background_gap_between_lines(
                &source,
                rect(18, 12, 90, 31),
                rect(18, 27, 90, 48),
            ),
            Some(29)
        );
    }

    #[test]
    fn a_large_neighbour_beyond_left_padding_keeps_its_soft_edge_and_the_name_keeps_its_descender()
    {
        let paper = [252, 252, 253];
        let paint = |x: u32, y: u32| {
            let distance = (x as f32 - 183.0).hypot(y as f32 - 54.0);
            if distance < 20.8 {
                let alpha = ((20.8 - distance) / 2.0).min(1.0);
                return paper.map(|c| (c as f32 * (1.0 - alpha) + 96.0 * alpha).round() as u8);
            }
            if [213, 217, 222, 228, 233, 238]
                .iter()
                .any(|&left| (left..left + 2).contains(&x))
                && (40..49).contains(&y)
                || (238..240).contains(&x) && (49..55).contains(&y)
                || (247..250).contains(&x) && y == 48
            {
                [66; 3]
            } else {
                paper
            }
        };
        let image = frame(270, 90, paint);
        let source = rect(205, 32, 257, 54);
        let metrics = super::single_line_glyph_metrics(&image, source, (0, 270)).unwrap();
        assert_eq!(metrics.extent.left, 213);
        assert!(metrics.extent.bottom >= 55);
        assert!(
            metrics.free_right >= 265,
            "the name's period is inside its own mask"
        );
        let with_icon = frame(270, 90, |x, y| {
            if (x, y) == (260, 34) {
                [25; 3]
            } else {
                paint(x, y)
            }
        });
        let blocked = super::single_line_glyph_metrics(&with_icon, source, (0, 270)).unwrap();
        assert_eq!(
            blocked.free_right, 258,
            "leave space before the adjacent icon"
        );
        let limit = metrics
            .repair_left_limit
            .expect("separate the adjacent shape before sampling");
        assert!((204..=212).contains(&limit));
        let regions = [source, metrics.extent].map(|r| {
            let r = r.inflate(2, 2);
            PixelRect {
                left: r.left.max(limit),
                ..r
            }
        });
        let repaired = repaired_pixels(&image, &regions, &[]);
        for y in 30..78 {
            for x in 160..205 {
                let at = ((y * 270 + x) * 4) as usize;
                assert_eq!(
                    &repaired[at..at + 3],
                    &paint(x, y),
                    "avatar pixel ({x},{y})"
                );
            }
        }
        for y in 40..55 {
            let at = ((y * 270 + 238) * 4) as usize;
            assert_eq!(
                &repaired[at..at + 3],
                &paper,
                "erase the complete descending stroke"
            );
        }
    }

    #[test]
    fn an_isolated_opening_quote_can_still_belong_to_a_padded_name() {
        let image = frame(270, 90, |x, y| {
            if (198..201).contains(&x) && (40..45).contains(&y)
                || [213, 217, 222, 228, 233, 238]
                    .iter()
                    .any(|&left| (left..left + 2).contains(&x))
                    && (40..49).contains(&y)
            {
                [66; 3]
            } else {
                [252, 252, 253]
            }
        });
        let metrics =
            super::single_line_glyph_metrics(&image, rect(205, 32, 257, 54), (0, 270)).unwrap();
        assert_eq!(metrics.extent.left, 198);
        assert_eq!(metrics.repair_left_limit, None);
    }

    #[test]
    fn glyph_metrics_find_the_ink_colour_height_and_a_quote_outside_the_box() {
        let frame = frame(140, 60, caption);

        let metrics = glyph_metrics(&frame, rect(36, 14, 90, 46), (0, 140)).unwrap();

        assert!(metrics.ink.iter().all(|&channel| channel >= 220));
        assert_eq!((metrics.extent.top, metrics.extent.bottom), (20, 40));
        assert_eq!(
            metrics.extent.left, 26,
            "the quote left of the box is claimed"
        );
        assert_eq!(metrics.extent.right, 84);
        assert_eq!(metrics.stroke, 4.0);
        assert_eq!(metrics.continues, (false, false));
        assert_eq!(metrics.core, (20, 40));
        // A gentle gradient is plain background, up to the image edge.
        assert_eq!(metrics.free_right, 140);
    }

    #[test]
    fn plain_background_beside_the_text_is_free_up_to_a_panel_edge() {
        // Light page; a darker panel starts at x 150.
        let frame = frame(220, 50, |x, y| {
            let stem = [20, 30, 40]
                .iter()
                .any(|left| (*left..left + 2).contains(&x));
            if (15..27).contains(&y) && stem {
                [40, 40, 40]
            } else if x >= 150 {
                [215, 215, 215]
            } else {
                [248, 248, 246]
            }
        });

        let metrics = glyph_metrics(&frame, rect(16, 10, 46, 32), (0, 220)).unwrap();

        assert_eq!(metrics.extent.right, 42);
        assert_eq!(metrics.free_right, 86, "twice the text's width at most");
        let near = glyph_metrics(&frame, rect(16, 10, 46, 32), (0, 70)).unwrap();
        assert_eq!(near.free_right, 70, "never past the next row");
        let panel = glyph_metrics(&frame, rect(56, 10, 86, 32), (0, 220));
        assert!(panel.is_none() || panel.is_some_and(|metrics| metrics.free_right <= 150));
    }

    #[test]
    fn the_core_band_ignores_a_busy_background_and_a_comma_tail() {
        // Row profile of "AUGUST 12, 2026" on a golden emblem (dota2.com):
        // background speckle above, the comma tail below the capitals.
        let counts = [
            6, 7, 7, 6, 6, 5, 4, 58, 58, 36, 35, 39, 44, 44, 40, 43, 56, 68, 2, 1, 0,
        ];

        assert_eq!(super::densest_band(&counts, 2), Some((7, 18)));
    }

    #[test]
    fn the_core_band_of_lowercase_text_is_its_x_height() {
        // "The International: Streams,": ascender rows, x-height, comma.
        let counts = [
            41, 47, 46, 36, 30, 31, 173, 208, 200, 153, 147, 141, 165, 163, 139, 142, 162, 204,
            196, 181, 4, 4, 3,
        ];

        assert_eq!(super::densest_band(&counts, 4), Some((6, 20)));
    }

    #[test]
    fn glyph_metrics_notice_text_of_the_same_line_beyond_the_box() {
        // "AUGUST 27, 2026" read as "AUGUST": the date's digits follow a
        // word space after the box.
        let frame = frame(160, 60, |x, y| {
            let stem = [40, 50, 60, 76, 86]
                .iter()
                .any(|left| (*left..left + 3).contains(&x));
            if (20..34).contains(&y) && stem {
                [200, 200, 200]
            } else {
                [20, 24, 30]
            }
        });

        let metrics = glyph_metrics(&frame, rect(36, 14, 66, 40), (0, 160)).unwrap();

        assert_eq!(metrics.extent.right, 63);
        assert_eq!(metrics.continues, (false, true));
    }

    #[test]
    fn glyph_metrics_never_claim_marks_beyond_the_neighbouring_row() {
        let frame = frame(140, 60, caption);

        let metrics = glyph_metrics(&frame, rect(36, 14, 90, 46), (32, 140)).unwrap();

        assert_eq!(metrics.extent.left, 40);
    }

    #[test]
    fn a_descender_cut_off_by_the_box_still_belongs_to_the_glyphs() {
        // Letters on rows 20..34 with a descender down to row 39; the OCR
        // box ends at row 36.
        let frame = frame(120, 60, |x, y| {
            let stems = [30, 40, 50, 60]
                .iter()
                .any(|left| (*left..left + 3).contains(&x));
            let descender = (40..43).contains(&x) && (34..39).contains(&y);
            if ((20..34).contains(&y) && stems) || descender {
                [230, 230, 230]
            } else {
                [20, 22, 26]
            }
        });

        let metrics = glyph_metrics(&frame, rect(26, 16, 70, 36), (0, 120)).unwrap();

        assert_eq!(metrics.core, (20, 34));
        assert_eq!(metrics.extent.bottom, 39);
    }

    #[test]
    fn anti_aliased_edges_do_not_thicken_the_stroke() {
        // 2 px stems with a half-tone pixel either side: regular text.
        let frame = frame(120, 60, |x, y| {
            let phase = (x + 10) % 10;
            if !(20..34).contains(&y) || !(20..100).contains(&x) {
                [20, 20, 20]
            } else if phase == 1 || phase == 2 {
                [220, 220, 220]
            } else if phase == 0 || phase == 3 {
                [150, 150, 150]
            } else {
                [20, 20, 20]
            }
        });

        let metrics = glyph_metrics(&frame, rect(16, 14, 104, 40), (0, 120)).unwrap();

        assert_eq!(metrics.stroke, 2.0);
    }

    #[test]
    fn a_button_edge_beside_the_text_is_not_more_text() {
        // Light text in a dark button whose 2 px light border is at x 60.
        let frame = frame(120, 50, |x, y| {
            let stem = [20, 30, 40]
                .iter()
                .any(|left| (*left..left + 2).contains(&x));
            if ((15..27).contains(&y) && stem) || (60..62).contains(&x) {
                [235, 235, 235]
            } else {
                [40, 32, 26]
            }
        });

        let metrics = glyph_metrics(&frame, rect(16, 10, 46, 32), (0, 120)).unwrap();

        assert_eq!(metrics.continues, (false, false));
        assert_eq!(metrics.free_right, 58, "up to the border, not over it");
    }

    #[test]
    fn the_thin_tip_of_the_last_letter_does_not_hide_the_room_after_it() {
        // Three stems; the last one has a one-pixel arm three columns long.
        let picture = |arm: std::ops::Range<u32>| {
            frame(160, 50, move |x, y| {
                let stem = [20, 30, 40]
                    .iter()
                    .any(|left| (*left..left + 2).contains(&x));
                if ((15..27).contains(&y) && stem) || ((42..45).contains(&x) && arm.contains(&y)) {
                    [40, 40, 40]
                } else {
                    [248, 248, 246]
                }
            })
        };

        let tip = glyph_metrics(&picture(16..17), rect(16, 10, 46, 32), (0, 160)).unwrap();
        assert_eq!(tip.extent.right, 42);
        assert_eq!(tip.free_right, 86, "twice the text's width at most");
    }

    #[test]
    fn a_dot_beside_the_text_is_not_the_tip_of_a_letter() {
        // Three stems and, after two empty columns, a dot of the artwork.
        let frame = frame(160, 50, |x, y| {
            let stem = [20, 30, 40]
                .iter()
                .any(|left| (*left..left + 2).contains(&x));
            if ((15..27).contains(&y) && stem) || ((44..46).contains(&x) && y == 20) {
                [40, 40, 40]
            } else {
                [248, 248, 246]
            }
        });

        let metrics = glyph_metrics(&frame, rect(16, 10, 46, 32), (0, 160)).unwrap();
        assert_eq!(metrics.extent.right, 42);
        assert_eq!(metrics.free_right, 42, "nothing may cover the dot");
    }

    #[test]
    fn plain_background_has_no_glyphs() {
        let frame = frame(80, 40, |_, _| [200, 200, 200]);

        assert_eq!(glyph_metrics(&frame, rect(10, 10, 60, 30), (0, 80)), None);
    }

    #[test]
    fn broad_badge_keeps_its_color_across_the_text_and_its_edges_sharp() {
        let blue = [118, 178, 232];
        let paper = [252; 3];
        let divider = [50; 3];
        let frame = frame(160, 56, |x, y| {
            let stroke = if y == 25 { 7 } else { 4 };
            if (25..135).contains(&x) && (16..38).contains(&y) && x % 10 < stroke {
                [12; 3]
            } else if x == 80 {
                divider
            } else if (13..41).contains(&y) {
                blue
            } else {
                paper
            }
        });
        let pixels = repaired_pixels(&frame, &[rect(20, 8, 140, 46)], &[]);
        let pixel = |x: usize, y: usize| &pixels[(y * 160 + x) * 4..][..3];

        for (x, y) in [(70, 16), (90, 25), (110, 37), (73, 13), (92, 40)] {
            assert_eq!(pixel(x, y), &blue, "badge at ({x}, {y})");
        }
        assert_eq!(pixel(73, 12), &paper);
        assert_eq!(pixel(92, 41), &paper);
        assert_eq!(pixel(80, 25), &divider);
    }

    #[test]
    fn matching_side_samples_alone_do_not_recolor_a_different_interior() {
        let blue = [118, 178, 232];
        let frame = frame(160, 56, |x, y| {
            if (13..41).contains(&y) && !(80..140).contains(&x) {
                blue
            } else {
                [252; 3]
            }
        });
        let pixels = repaired_pixels(&frame, &[rect(20, 8, 140, 46)], &[]);
        assert!(pixels[(25 * 160 + 90) * 4] > 195);
    }

    #[test]
    fn a_repaired_region_continues_the_background_gradient_and_hides_the_text() {
        let frame = frame(140, 60, caption);

        let pixels = repaired_pixels(&frame, &[rect(22, 16, 88, 44)], &[]);

        let at = |x: usize, y: usize| {
            let offset = (y * 140 + x) * 4;
            [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
        };
        for (x, y) in [(42, 30), (62, 22), (28, 24), (82, 38)] {
            let [red, green, blue] = at(x, y);
            let expected = 20 + (y / 4) as u8;
            assert!(
                red.abs_diff(expected) <= 3,
                "({x},{y}) red {red} != {expected}"
            );
            assert!(green.abs_diff(30) <= 3 && blue.abs_diff(40) <= 3);
        }
        // Outside the region nothing changes.
        assert_eq!(at(100, 30), [27, 30, 40]);
    }

    #[test]
    fn a_fill_under_a_kept_row_samples_the_background_beyond_it() {
        // A replaced row directly below a kept white title: its top edge must
        // come from the background above the title, not from the title.
        let frame = frame(120, 80, |x, y| {
            if (10..30).contains(&y) && (20..100).contains(&x) && x % 6 < 3 {
                [250, 250, 250]
            } else {
                [30, 34, 40]
            }
        });

        let pixels = repaired_pixels(&frame, &[rect(20, 30, 100, 50)], &[rect(18, 8, 102, 30)]);

        for x in [24, 60, 96] {
            let offset = (32 * 120 + x) * 4;
            let red = pixels[offset];
            assert!(
                red <= 40,
                "x {x}: the kept title bled into the fill ({red})"
            );
        }
    }

    #[test]
    fn protected_text_keeps_its_pixels_inside_a_repaired_region() {
        let frame = frame(140, 60, caption);

        let pixels = repaired_pixels(&frame, &[rect(22, 16, 88, 44)], &[rect(58, 16, 66, 44)]);

        let offset = (30 * 140 + 61) * 4;
        assert_eq!(&pixels[offset..offset + 3], &[240, 236, 228]);
    }

    #[test]
    fn sampling_exclusion_does_not_preserve_ink_in_the_paint_target() {
        let frame = frame(100, 70, |x, y| {
            if ((25..75).contains(&x) && (25..38).contains(&y))
                || ((10..90).contains(&x) && (35..55).contains(&y))
            {
                [15; 3]
            } else {
                [230; 3]
            }
        });
        let (pixels, complete) = repaired_pixels_with_sampling_exclusions(
            &frame,
            &[rect(20, 20, 80, 40)],
            &[rect(48, 28, 52, 32)],
            &[rect(10, 35, 90, 55)],
        );
        assert!(complete);
        assert!(
            pixels[(37 * 100 + 50) * 4] >= 220,
            "overlapping source ink must still be erased"
        );
        assert_eq!(
            pixels[(30 * 100 + 50) * 4],
            15,
            "explicit protected pixels stay unchanged"
        );
        assert_eq!(
            pixels[(45 * 100 + 50) * 4],
            15,
            "sampling exclusion is not another paint target"
        );
        assert_eq!(frame.pixel(50, 37).unwrap()[0], 15);
    }

    #[test]
    fn blocked_sampling_rays_use_clean_corners_and_report_no_background_honestly() {
        let target = rect(20, 20, 40, 40);
        let exclusions = [
            rect(20, 0, 40, 20),
            rect(20, 40, 40, 60),
            rect(0, 20, 20, 40),
            rect(40, 20, 60, 40),
        ];
        let frame = frame(60, 60, |x, y| {
            if (20..40).contains(&x) || (20..40).contains(&y) {
                [15; 3]
            } else {
                [230; 3]
            }
        });
        let (pixels, complete) =
            repaired_pixels_with_sampling_exclusions(&frame, &[target], &[], &exclusions);
        assert!(complete);
        assert_eq!(pixels[(30 * 60 + 30) * 4], 230);
        assert_eq!(pixels[(10 * 60 + 30) * 4], 15);
        let (pixels, complete) =
            repaired_pixels_with_sampling_exclusions(&frame, &[target], &[], &[rect(0, 0, 60, 60)]);
        assert!(!complete);
        assert_eq!(pixels, frame.pixels);
    }

    #[test]
    fn upper_components_keep_ambiguous_and_lower_foreground() {
        let above = rect(10, 10, 110, 30);
        let below = rect(10, 24, 110, 45);
        let source = frame(125, 60, |x, y| {
            if (x == 20 && (16..28).contains(&y))
                || (x == 35 && (21..36).contains(&y))
                || (x == 40 && (25..35).contains(&y))
                || (x, y) == (55, 27)
            {
                [30; 3]
            } else {
                [255; 3]
            }
        });
        let owned =
            super::anchored_overlap_ink(&source, above, below, super::InkAnchor::Above).unwrap();
        let mut points: Vec<_> = owned.iter().map(|r| (r.left, r.top)).collect();
        points.sort_unstable();
        assert_eq!(points, [(20, 24), (20, 25), (20, 26), (20, 27)]);
    }

    #[test]
    fn lower_padding_repair_requires_a_component_anchored_only_to_the_lower_text() {
        let above = rect(10, 10, 110, 30);
        let below = rect(10, 24, 110, 45);
        let source = frame(125, 60, |x, y| {
            if (x == 20 && (18..28).contains(&y)) // upper glyph
                || (x == 42 && (19..35).contains(&y)) // joins both lines
                || (x, y) == (55, 27) // isolated
                || ((8..13).contains(&x) && (28..35).contains(&y)) // crosses the side
                || ((62..93).contains(&x) && (29..33).contains(&y)) // wide graphic
                || (x == 30 && (27..35).contains(&y)) || (x, y) == (29, 26)
            {
                [35; 3]
            } else if (x, y) == (28, 25) {
                [235; 3] // light edge connected to the lower glyph
            } else {
                [255; 3]
            }
        });
        let owned = super::lower_ink_inside_upper_padding(&source, above, below).unwrap();
        let mut points: Vec<_> = owned
            .iter()
            .flat_map(|r| {
                (r.top..r.bottom).flat_map(move |y| (r.left..r.right).map(move |x| (y, x)))
            })
            .collect();
        points.sort_unstable();
        assert_eq!(points, [(25, 28), (26, 29), (27, 30), (28, 30), (29, 30)]);

        let (pixels, _) = super::repaired_pixels_with_owned_overlap(
            &source,
            &[below.inflate(2, 2)],
            &[above, rect(30, 29, 31, 30)],
            &[above],
            &owned,
        );
        let pixel = |x: usize, y: usize| pixels[(125 * y + x) * 4];
        assert!(pixel(30, 28) > 230);
        for (x, y) in [(20, 25), (42, 28), (55, 27), (11, 29), (70, 29), (30, 29)] {
            assert_eq!(pixel(x, y), 35, "protected foreground at {x},{y}");
        }
    }

    #[test]
    fn a_pale_seam_reclaims_upper_ink_without_erasing_a_kept_line_or_icon() {
        let above = rect(10, 8, 42, 28);
        let below = rect(8, 21, 60, 42);
        let fixture = |crossing| {
            frame(72, 48, |x, y| {
                if ((15..=16).contains(&x) && (14..25).contains(&y))
                    || ((15..=19).contains(&x) && (26..36).contains(&y))
                    || ((20..=21).contains(&x) && (22..=23).contains(&y))
                    || ((27..=28).contains(&x) && (22..=23).contains(&y))
                    || (crossing == Some(x) && (24..27).contains(&y))
                {
                    [32; 3]
                } else if x == 16 && y == 25 {
                    [236; 3]
                } else if x == 19 && y == 21 {
                    [254; 3]
                } else if (x, y) == (18, 20) || (x, y) == (17, 21) {
                    [236; 3]
                } else {
                    [255; 3]
                }
            })
        };
        for crossing in [None, Some(16), Some(45)] {
            let frame = fixture(crossing);
            let owned = super::upper_ink_inside_lower_padding(&frame, above, below, false)
                .unwrap_or_default();
            let (pixels, _) = super::repaired_pixels_with_owned_overlap(
                &frame,
                &[above.inflate(2, 2)],
                &[below],
                &[below],
                &owned,
            );
            let pixel = |x: usize, y: usize| pixels[(72 * y + x) * 4];
            assert_eq!(
                pixel(20, 22),
                if crossing.is_some() { 32 } else { 255 },
                "a pale in-glyph connection only counts across a clear seam"
            );
            assert_eq!(
                pixel(27, 22),
                32,
                "keep the unconnected icon in the overlap"
            );
            assert_eq!(
                pixel(16, 25),
                if crossing == Some(16) { 32 } else { 236 },
                "keep the seam itself"
            );
            assert_eq!(pixel(16, 26), 32, "keep the lower glyph");
        }
    }

    #[test]
    fn only_the_proven_upper_stroke_is_erased_from_lower_box_padding() {
        let above = rect(10, 10, 35, 27);
        let below = rect(9, 22, 58, 40);
        let paint = |x, y| {
            if (20..23).contains(&x) && (16..26).contains(&y)
                || (20..24).contains(&x) && (28..35).contains(&y)
                || (x, y) == (30, 22)
            {
                [30; 3]
            } else if (x, y) == (22, 26) {
                [233; 3]
            } else {
                [252; 3]
            }
        };
        let source = frame(68, 49, paint);
        let owned = super::upper_ink_inside_lower_padding(&source, above, below, false).unwrap();
        let (pixels, complete) = super::repaired_pixels_with_owned_overlap(
            &source,
            &[above.inflate(0, 2)],
            &[below],
            &[below],
            &owned,
        );
        assert!(complete);
        for (x, y, expected) in [(21, 25, 252), (22, 26, 233), (21, 28, 30), (30, 22, 30)] {
            assert_eq!(pixels[(y * 68 + x) * 4], expected, "pixel at {x},{y}");
        }
        let joined = frame(68, 49, |x, y| {
            if x == 21 && (23..=27).contains(&y) {
                [30; 3]
            } else {
                paint(x, y)
            }
        });
        assert!(super::upper_ink_inside_lower_padding(&joined, above, below, false).is_none());
    }
}
