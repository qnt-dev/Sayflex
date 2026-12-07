use std::collections::{HashMap, HashSet};

use rust_protocol::{OcrFailureKind, OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

const MAX_DENSE_BLOCK_LINES: u64 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedText {
    pub text: String,
    pub blocks: Vec<ReconstructedBlock>,
    /// OCR rows in reading order, retaining the exact rectangles that were
    /// detected in the crop. `blocks` are semantic context groups; these
    /// elements are the only geometry suitable for replacing text in-place.
    pub elements: Vec<ReconstructedElement>,
    pub accepted_line_count: usize,
    pub average_confidence_milli: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedBlock {
    pub text: String,
    pub bounds: rust_protocol::PhysicalRect,
    pub confidence_milli: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedElement {
    pub text: String,
    pub bounds: rust_protocol::PhysicalRect,
    pub quad: Option<PhysicalQuad>,
    pub confidence_milli: u16,
    pub ocr_readings_disagree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructedVisualRow {
    pub text: String,
    pub bounds: rust_protocol::PhysicalRect,
    pub quad: Option<PhysicalQuad>,
    pub fragments: Vec<rust_protocol::PhysicalRect>,
    pub fragment_quads: Vec<PhysicalQuad>,
    pub confidence_milli: u16,
    pub ocr_readings_disagree: bool,
}

pub fn reconstruct_visual_rows(elements: &[ReconstructedElement]) -> Vec<ReconstructedVisualRow> {
    group_visual_rows(elements)
        .into_iter()
        .map(VisualRowBuilder::finish)
        .collect()
}

fn group_visual_rows(elements: &[ReconstructedElement]) -> Vec<VisualRowBuilder<'_>> {
    let mut rows: Vec<VisualRowBuilder<'_>> = Vec::new();
    for element in elements {
        let target = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.accepts(element))
            .min_by_key(|(_, row)| row.baseline_distance(element))
            .map(|(index, _)| index);
        if let Some(index) = target {
            rows[index].push(element);
        } else {
            rows.push(VisualRowBuilder::new(element));
        }
    }
    rows
}

/// Conservatively join wrapped document lines after detecting visual rows.
/// Short labels, separate columns, dates and unknown legacy geometry retain
/// their own blocks. Exact line polygons remain available for source masks.
pub fn reconstruct_visual_paragraphs(
    rows: &[ReconstructedVisualRow],
) -> Vec<ReconstructedVisualRow> {
    let mut spellings: HashMap<&str, Vec<PhysicalQuad>> = HashMap::new();
    for row in rows {
        let quad = row.quad.filter(|quad| quad.is_within(row.bounds));
        for word in written_words(&row.text) {
            spellings.entry(word).or_default().extend(quad);
        }
    }
    let mut paragraphs: Vec<ReconstructedVisualRow> = Vec::new();
    let mut previous: Option<&ReconstructedVisualRow> = None;
    let mut line_count = 0_u64;
    let mut previous_step: Option<f64> = None;
    for (index, row) in rows.iter().enumerate() {
        let step = previous.and_then(|previous| {
            let frame = QuadFrame::new(previous.quad?);
            let a = frame.extent(previous.quad?);
            let b = frame.extent(row.quad?);
            Some((b.1 + b.3 - a.1 - a.3) * 0.5)
        });
        let begins_wrapped_word = rows.get(index + 1).is_some_and(|next| {
            hyphenated_word(&row.text, &next.text).is_some() && paragraph_continues(row, next)
        });
        let joins = previous.is_some_and(|previous| paragraph_continues(previous, row))
            // Detector polygons include padding around the ink. Once a
            // paragraph establishes its spacing, a larger blank-line gap
            // must not be mistaken for another line of that paragraph.
            && previous_step.zip(step).is_none_or(|(previous, next)| next <= previous * 1.5)
            && line_count < MAX_DENSE_BLOCK_LINES
            && (!begins_wrapped_word || line_count + 1 < MAX_DENSE_BLOCK_LINES)
            && paragraphs.last().is_some_and(|paragraph| {
                paragraph.text.len() + row.text.len()
                    < rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES
            });
        if joins {
            let paragraph = paragraphs.last_mut().expect("previous paragraph");
            let old_count = paragraph.fragments.len() as u64;
            let next_count = row.fragments.len() as u64;
            let confidence = u64::from(paragraph.confidence_milli) * old_count
                + u64::from(row.confidence_milli) * next_count;
            let previous = previous.expect("previous visual row");
            let previous_quad = previous.quad.expect("validated previous visual row");
            match hyphen_at_break(
                &previous.text,
                &row.text,
                |word| {
                    spellings
                        .get(word)
                        .is_some_and(|quads| visual_spelling_in_column(previous_quad, quads))
                },
                |word| spellings.contains_key(word),
            ) {
                Some(hyphen) => {
                    hyphen.apply(&mut paragraph.text);
                    paragraph.text.push_str(row.text.trim());
                }
                None => append_visual_fragment(&mut paragraph.text, &row.text),
            }
            paragraph.fragments.extend_from_slice(&row.fragments);
            paragraph
                .fragment_quads
                .extend_from_slice(&row.fragment_quads);
            let quad = QuadFrame::new(paragraph.quad.expect("validated paragraph geometry"))
                .enclose(paragraph.fragment_quads.iter().copied());
            paragraph.quad = Some(quad);
            paragraph.bounds =
                union_rect(union_rect(paragraph.bounds, row.bounds), quad_bounds(quad));
            paragraph.confidence_milli = (confidence / (old_count + next_count).max(1)) as u16;
            paragraph.ocr_readings_disagree |= row.ocr_readings_disagree;
            line_count += 1;
        } else {
            paragraphs.push(row.clone());
            line_count = 1;
        }
        previous_step = if joins { step } else { None };
        previous = Some(row);
    }
    paragraphs
}

fn visual_spelling_in_column(previous: PhysicalQuad, witnesses: &[PhysicalQuad]) -> bool {
    let frame = QuadFrame::new(previous);
    let (left, top, _, bottom) = frame.extent(previous);
    witnesses.iter().copied().any(|witness| {
        let (witness_left, witness_top, _, witness_bottom) = frame.extent(witness);
        let height = (bottom - top).max(witness_bottom - witness_top).max(1.0);
        frame.follows_paragraph_direction(QuadFrame::new(witness))
            && (witness_left - left).abs() <= height
    })
}

fn paragraph_continues(previous: &ReconstructedVisualRow, next: &ReconstructedVisualRow) -> bool {
    let (Some(previous_quad), Some(next_quad)) = (previous.quad, next.quad) else {
        return false;
    };
    if !previous_quad.is_within(previous.bounds)
        || !next_quad.is_within(next.bounds)
        || previous.fragment_quads.is_empty()
        || next.fragment_quads.is_empty()
        || previous.fragment_quads.len() != previous.fragments.len()
        || next.fragment_quads.len() != next.fragments.len()
        || starts_list_item(&next.text)
        || labeled_field_value(&next.text).is_some()
        || labeled_field_value(&previous.text) == Some("")
        || is_russian_read_more_label(&previous.text)
        || is_russian_read_more_label(&next.text)
    {
        return false;
    }
    let frame = QuadFrame::new(previous_quad);
    let other = QuadFrame::new(next_quad);
    if !frame.follows_paragraph_direction(other) {
        return false;
    }
    let a = frame.extent(previous_quad);
    let b = frame.extent(next_quad);
    let height = (a.3 - a.1).max(1.0);
    let next_height = (b.3 - b.1).max(1.0);
    let step = (b.1 + b.3 - a.1 - a.3) * 0.5;
    let minimum_height = height.min(next_height);
    let maximum_height = height.max(next_height);
    let indent = b.0 - a.0;
    let aligned = indent.abs() <= maximum_height
        || (starts_list_item(&previous.text) && indent > 0.0 && indent <= 2.0 * maximum_height);
    // A detector's box includes padding above and below the ink. Lines that
    // visibly wrap in a dense list can therefore overlap by more than 25%.
    let unfinished = previous.text.trim_end().ends_with(|character: char| {
        character.is_alphabetic() || matches!(character, '-' | '\u{00AD}')
    });
    let minimum_step = minimum_height * if unfinished { 0.65 } else { 0.75 };
    // A short final line ends a paragraph. A full-width line may contain a
    // sentence ending, so punctuation alone is not a paragraph boundary.
    let wrapped_word = indent.abs() <= maximum_height * 0.5
        && hyphenated_word(&previous.text, &next.text).is_some();
    (a.2 - a.0 >= height * 12.0 || wrapped_word)
        && maximum_height <= minimum_height * 1.4
        && aligned
        // The detector rounds both ends of a dense line to capture pixels.
        && (step >= minimum_step || (unfinished && step + 0.5 >= minimum_step))
        && step <= maximum_height * 1.8
}

struct VisualRowBuilder<'a> {
    bounds: rust_protocol::PhysicalRect,
    quad: Option<PhysicalQuad>,
    parts: Vec<&'a ReconstructedElement>,
    confidence_total: u64,
    contains_unmergeable_noise: bool,
}

impl<'a> VisualRowBuilder<'a> {
    fn new(element: &'a ReconstructedElement) -> Self {
        let quad = element.quad.filter(|quad| quad.is_within(element.bounds));
        Self {
            bounds: element.bounds,
            quad,
            parts: vec![element],
            confidence_total: u64::from(element.confidence_milli),
            contains_unmergeable_noise: is_unmergeable_noise(element),
        }
    }

    fn accepts(&self, element: &ReconstructedElement) -> bool {
        if self.contains_unmergeable_noise
            || is_unmergeable_noise(element)
            || read_more_words(
                self.parts
                    .iter()
                    .flat_map(|part| part.text.split_whitespace()),
            )
            || is_russian_read_more_label(&element.text)
        {
            return false;
        }
        match (
            self.quad,
            element.quad.filter(|quad| quad.is_within(element.bounds)),
        ) {
            (Some(row), Some(next)) => return oriented_fragments_share_row(row, next),
            // Unknown orientation must not enlarge a known slanted line.
            (Some(_), None) | (None, Some(_)) => return false,
            (None, None) => {}
        }
        let row_top = i64::from(self.bounds.y);
        let row_bottom = row_top.saturating_add(i64::from(self.bounds.height));
        let element_top = i64::from(element.bounds.y);
        let element_bottom = element_top.saturating_add(i64::from(element.bounds.height));
        let vertical_intersection = row_bottom
            .min(element_bottom)
            .saturating_sub(row_top.max(element_top));
        let smaller_height = i64::from(self.bounds.height.min(element.bounds.height).max(1));
        if vertical_intersection.saturating_mul(100) < smaller_height.saturating_mul(45) {
            return false;
        }

        let row_left = i64::from(self.bounds.x);
        let row_right = row_left.saturating_add(i64::from(self.bounds.width));
        let element_left = i64::from(element.bounds.x);
        let element_right = element_left.saturating_add(i64::from(element.bounds.width));
        let horizontal_overlap = row_right.min(element_right) - row_left.max(element_left);
        if horizontal_overlap.saturating_mul(4)
            > i64::from(self.bounds.width.min(element.bounds.width))
        {
            return false;
        }
        let horizontal_gap = if row_right < element_left {
            element_left.saturating_sub(row_right)
        } else if element_right < row_left {
            row_left.saturating_sub(element_right)
        } else {
            0
        };
        // A word space is a fraction of the text height, and where the
        // detector does split a phrase its boxes touch or overlap. One and a
        // half heights joined the titles of two neighbouring news cards (51 px
        // apart at 41 px) and a caption with the link beside it (LATEST NEWS,
        // VIEW ALL: 15 px at 21 px) into single rows, so each was translated
        // as one phrase.
        let maximum_gap = 12_i64.max(smaller_height / 2);
        horizontal_gap <= maximum_gap
    }

    fn baseline_distance(&self, element: &ReconstructedElement) -> u64 {
        if let (Some(row), Some(next)) = (self.quad, element.quad) {
            let frame = QuadFrame::new(row);
            return (frame.extent(row).3 - frame.extent(next).3).abs().round() as u64;
        }
        let row_baseline = i64::from(self.bounds.y).saturating_add(i64::from(self.bounds.height));
        let element_baseline =
            i64::from(element.bounds.y).saturating_add(i64::from(element.bounds.height));
        row_baseline.abs_diff(element_baseline)
    }

    fn push(&mut self, element: &'a ReconstructedElement) {
        self.parts.push(element);
        self.bounds = union_rect(self.bounds, element.bounds);
        if let Some(row) = self.quad {
            let quad = QuadFrame::new(row).enclose(self.parts.iter().filter_map(|part| part.quad));
            self.bounds = union_rect(self.bounds, quad_bounds(quad));
            self.quad = Some(quad);
        }
        self.confidence_total = self
            .confidence_total
            .saturating_add(u64::from(element.confidence_milli));
    }

    fn finish(mut self) -> ReconstructedVisualRow {
        let text = if self.parts.len() == 1 {
            self.parts[0].text.clone()
        } else {
            order_row_fragments(&mut self.parts, self.quad);
            let mut text = String::new();
            for part in &self.parts {
                append_visual_fragment(&mut text, &part.text);
            }
            text
        };
        ReconstructedVisualRow {
            text,
            bounds: self.bounds,
            quad: self.quad,
            fragments: self.parts.iter().map(|part| part.bounds).collect(),
            fragment_quads: self
                .parts
                .iter()
                .filter_map(|part| part.quad.filter(|quad| quad.is_within(part.bounds)))
                .collect(),
            confidence_milli: u16::try_from(self.confidence_total / self.parts.len() as u64)
                .unwrap_or(u16::MAX),
            ocr_readings_disagree: self.parts.iter().any(|part| part.ocr_readings_disagree),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextDirection {
    LeftToRight,
    RightToLeft,
}

fn fragment_direction(text: &str) -> Option<TextDirection> {
    let letter = text.chars().find(|ch| ch.is_alphabetic())?;
    // Arabic and Hebrew letters, including their presentation forms. Numbers
    // carry no evidence for the base direction and retain their internal order.
    Some(
        if matches!(
            letter,
            '\u{0590}'..='\u{08FF}' | '\u{FB1D}'..='\u{FDFF}' |
            '\u{FE70}'..='\u{FEFC}' | '\u{1EE00}'..='\u{1EEFF}'
        ) {
            TextDirection::RightToLeft
        } else {
            TextDirection::LeftToRight
        },
    )
}

fn order_row_fragments(parts: &mut [&ReconstructedElement], quad: Option<PhysicalQuad>) {
    let frame = quad.map(QuadFrame::new);
    let position = |part: &ReconstructedElement| {
        if let (Some(frame), Some(quad)) = (frame, part.quad) {
            frame.extent(quad).0
        } else {
            f64::from(part.bounds.x)
        }
    };
    parts.sort_by(|left, right| position(left).total_cmp(&position(right)));

    let mut directions = parts
        .iter()
        .filter_map(|part| fragment_direction(&part.text));
    let Some(first) = directions.next() else {
        return;
    };
    let mut last = first;
    let mut rtl = usize::from(first == TextDirection::RightToLeft);
    let mut ltr = 1 - rtl;
    for direction in directions {
        last = direction;
        if direction == TextDirection::RightToLeft {
            rtl += 1;
        } else {
            ltr += 1;
        }
    }
    if rtl == 0 {
        return;
    }
    // Matching edges identify the surrounding phrase even when it contains a
    // long foreign title. Without a supplied paragraph direction, use the
    // predominant fragment direction for conflicting edges, preferring LTR on ties.
    let base = if first == last {
        first
    } else if rtl > ltr {
        TextDirection::RightToLeft
    } else {
        TextDirection::LeftToRight
    };
    if base == TextDirection::RightToLeft {
        parts.reverse();
    }
    // An embedded phrase is read in its own direction. Its year or other weak
    // fragments follow it, while a standalone number keeps its place in the
    // surrounding phrase. Characters inside OCR fragments are already logical.
    for run in parts.split_mut(|part| fragment_direction(&part.text) == Some(base)) {
        if run
            .iter()
            .any(|part| fragment_direction(&part.text).is_some())
        {
            run.reverse();
        }
    }
}

/// Use the text's own baseline/normal axes, not the tall screen-aligned
/// rectangle produced by an inclined line. Coordinates remain crop-local.
#[derive(Clone, Copy)]
struct QuadFrame {
    x: f64,
    y: f64,
}

impl QuadFrame {
    fn new(quad: PhysicalQuad) -> Self {
        let [tl, tr, br, bl] = quad.points;
        let x = f64::from(tr.x) - f64::from(tl.x) + f64::from(br.x) - f64::from(bl.x);
        let y = f64::from(tr.y) - f64::from(tl.y) + f64::from(br.y) - f64::from(bl.y);
        let length = x.hypot(y).max(1.0);
        Self {
            x: x / length,
            y: y / length,
        }
    }

    fn follows_paragraph_direction(self, other: Self) -> bool {
        self.x * other.x + self.y * other.y >= 3_f64.to_radians().cos()
    }

    fn extent(self, quad: PhysicalQuad) -> (f64, f64, f64, f64) {
        quad.points.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |(left, top, right, bottom), point| {
                let x = f64::from(point.x) * self.x + f64::from(point.y) * self.y;
                let y = -f64::from(point.x) * self.y + f64::from(point.y) * self.x;
                (left.min(x), top.min(y), right.max(x), bottom.max(y))
            },
        )
    }

    fn enclose(self, quads: impl Iterator<Item = PhysicalQuad>) -> PhysicalQuad {
        let (left, top, right, bottom) = quads.map(|quad| self.extent(quad)).fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        );
        PhysicalQuad {
            points: [(left, top), (right, top), (right, bottom), (left, bottom)].map(|(x, y)| {
                PhysicalPoint {
                    x: (x * self.x - y * self.y).round() as i32,
                    y: (x * self.y + y * self.x).round() as i32,
                }
            }),
        }
    }
}

fn oriented_fragments_share_row(row: PhysicalQuad, next: PhysicalQuad) -> bool {
    let frame = QuadFrame::new(row);
    let other = QuadFrame::new(next);
    // Five degrees permits detector noise, without joining different slopes.
    if frame.x * other.x + frame.y * other.y < 5_f64.to_radians().cos() {
        return false;
    }
    let a = frame.extent(row);
    let b = frame.extent(next);
    let height = (a.3 - a.1).min(b.3 - b.1).max(1.0);
    // Padded OCR boxes can touch across different lines. A taller word can
    // still share a baseline with a smaller word in the same line.
    let vertically_aligned =
        (a.3 - b.3).abs() <= height * 0.25 || ((a.1 + a.3) - (b.1 + b.3)).abs() <= height * 0.70;
    let vertical_overlap = a.3.min(b.3) - a.1.max(b.1);
    let horizontal_overlap = a.2.min(b.2) - a.0.max(b.0);
    let width = (a.2 - a.0).min(b.2 - b.0).max(1.0);
    vertically_aligned
        && vertical_overlap >= height * 0.45
        && horizontal_overlap <= width * 0.25
        && -horizontal_overlap <= 12_f64.max(height * 0.5)
}

pub(super) fn quad_bounds(quad: PhysicalQuad) -> PhysicalRect {
    let left = quad
        .points
        .iter()
        .map(|point| point.x)
        .min()
        .unwrap_or_default();
    let top = quad
        .points
        .iter()
        .map(|point| point.y)
        .min()
        .unwrap_or_default();
    let right = quad
        .points
        .iter()
        .map(|point| point.x)
        .max()
        .unwrap_or(left);
    let bottom = quad.points.iter().map(|point| point.y).max().unwrap_or(top);
    PhysicalRect {
        x: left,
        y: top,
        width: u32::try_from(i64::from(right) - i64::from(left)).unwrap_or(u32::MAX),
        height: u32::try_from(i64::from(bottom) - i64::from(top)).unwrap_or(u32::MAX),
    }
}

pub fn is_russian_read_more_label(text: &str) -> bool {
    read_more_words(text.split_whitespace())
}

fn read_more_words<'a>(mut words: impl Iterator<Item = &'a str>) -> bool {
    matches!(words.next(), Some("Читать" | "читать" | "ЧИТАТЬ"))
        && matches!(
            words.next(),
            Some("ещё" | "еще" | "Ещё" | "Еще" | "ЕЩЁ" | "ЕЩЕ")
        )
        && words.next().is_none()
}

fn is_unmergeable_noise(element: &ReconstructedElement) -> bool {
    element.confidence_milli < 650 && !element.text.chars().any(char::is_alphabetic)
}

fn append_visual_fragment(row: &mut String, fragment: &str) {
    let fragment = fragment.trim();
    if fragment.is_empty() {
        return;
    }
    let fragment_starts_with_closing_punctuation = fragment
        .chars()
        .next()
        .is_some_and(|character| ",.;:!?)]}".contains(character));
    let row_ends_with_opening_punctuation = row
        .chars()
        .next_back()
        .is_some_and(|character| "([{«".contains(character));
    let adjacent_han = row.ends_with(is_han) && fragment.starts_with(is_han);
    if !row.is_empty()
        && !row.ends_with(char::is_whitespace)
        && !fragment_starts_with_closing_punctuation
        && !row_ends_with_opening_punctuation
        && !adjacent_han
    {
        row.push(' ');
    }
    row.push_str(fragment);
}

fn is_han(character: char) -> bool {
    matches!(
        character,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{323AF}'
    ) && character.is_alphabetic()
}

fn union_rect(
    left: rust_protocol::PhysicalRect,
    right: rust_protocol::PhysicalRect,
) -> rust_protocol::PhysicalRect {
    let union_left = i64::from(left.x).min(i64::from(right.x));
    let union_top = i64::from(left.y).min(i64::from(right.y));
    let union_right = i64::from(left.x)
        .saturating_add(i64::from(left.width))
        .max(i64::from(right.x).saturating_add(i64::from(right.width)));
    let union_bottom = i64::from(left.y)
        .saturating_add(i64::from(left.height))
        .max(i64::from(right.y).saturating_add(i64::from(right.height)));
    rust_protocol::PhysicalRect {
        x: i32::try_from(union_left).unwrap_or(i32::MIN),
        y: i32::try_from(union_top).unwrap_or(i32::MIN),
        width: u32::try_from(union_right.saturating_sub(union_left)).unwrap_or(u32::MAX),
        height: u32::try_from(union_bottom.saturating_sub(union_top)).unwrap_or(u32::MAX),
    }
}

#[derive(Clone, Copy)]
struct AcceptedLine<'a> {
    index: usize,
    text: &'a str,
    source: &'a OcrLine,
    reading_bounds: PhysicalRect,
}

#[derive(Default)]
struct Column<'a> {
    lines: Vec<AcceptedLine<'a>>,
    left_sum: i64,
    min_x: i64,
    max_x: i64,
    min_y: i64,
    max_y: i64,
}

impl<'a> Column<'a> {
    fn new(line: AcceptedLine<'a>) -> Self {
        let left = i64::from(line.reading_bounds.x);
        let right = left.saturating_add(i64::from(line.reading_bounds.width));
        let top = i64::from(line.reading_bounds.y);
        Self {
            lines: vec![line],
            left_sum: left,
            min_x: left,
            max_x: right,
            min_y: top,
            max_y: top + i64::from(line.reading_bounds.height),
        }
    }

    fn anchor_x(&self) -> i64 {
        self.left_sum / i64::try_from(self.lines.len()).unwrap_or(1)
    }

    fn accepts(&self, line: AcceptedLine<'_>, tolerance: i64) -> bool {
        let left = i64::from(line.reading_bounds.x);
        let right = left.saturating_add(i64::from(line.reading_bounds.width));
        let overlap = self.max_x.min(right).saturating_sub(self.min_x.max(left));
        let line_width = right.saturating_sub(left).max(1);
        let column_width = self.max_x.saturating_sub(self.min_x).max(1);
        left.abs_diff(self.anchor_x()) <= u64::try_from(tolerance).unwrap_or(u64::MAX)
            || overlap.saturating_mul(2) >= line_width.min(column_width)
    }

    fn push(&mut self, line: AcceptedLine<'a>) {
        let left = i64::from(line.reading_bounds.x);
        let right = left.saturating_add(i64::from(line.reading_bounds.width));
        let top = i64::from(line.reading_bounds.y);
        self.lines.push(line);
        self.left_sum = self.left_sum.saturating_add(left);
        self.min_x = self.min_x.min(left);
        self.max_x = self.max_x.max(right);
        self.min_y = self.min_y.min(top);
        self.max_y = self.max_y.max(top + i64::from(line.reading_bounds.height));
    }
}

fn order_columns(columns: &mut [Column<'_>]) {
    // Separate columns, including sparse controls, retain left-to-right order.
    // An offset heading can share horizontal space with the text below it.
    columns.sort_by_key(|column| column.min_x);
    let mut group_start = 0;
    let mut group_right = i64::MIN;
    for index in 0..columns.len() {
        if columns[index].min_x >= group_right {
            order_columns_within_shared_span(&mut columns[group_start..index]);
            group_start = index;
        }
        group_right = group_right.max(columns[index].max_x);
    }
    order_columns_within_shared_span(&mut columns[group_start..]);
}

fn order_columns_within_shared_span(columns: &mut [Column<'_>]) {
    // Keep side-by-side rows together. Read vertically separate groups from
    // top to bottom so a shifted heading still precedes its subtitle.
    columns.sort_by_key(|column| column.min_y);
    let mut group_start = 0;
    let mut group_bottom = i64::MIN;
    for index in 0..columns.len() {
        if columns[index].min_y >= group_bottom {
            columns[group_start..index].sort_by_key(Column::anchor_x);
            group_start = index;
        }
        group_bottom = group_bottom.max(columns[index].max_y);
    }
    columns[group_start..].sort_by_key(Column::anchor_x);
}

pub fn reconstruct_text(
    lines: &[OcrLine],
    min_confidence_milli: u16,
) -> Result<ReconstructedText, OcrFailureKind> {
    let mut document = reconstruct_lines(lines, min_confidence_milli)?;
    let starts_rtl = |part: &ReconstructedElement| {
        fragment_direction(&part.text) == Some(TextDirection::RightToLeft)
    };
    if document.elements.len() > 1 && document.elements.iter().any(starts_rtl) {
        let rows = group_visual_rows(&document.elements);
        let joins_rtl = |row: &VisualRowBuilder<'_>| {
            row.parts.len() > 1 && row.parts.iter().any(|part| starts_rtl(part))
        };
        if rows.iter().any(joins_rtl) {
            // Screen translation uses these same visual rows. Merge the RTL
            // lines for nearby text context too, retaining the original
            // elements, masks and recognition statistics in the document.
            let mut context_lines = Vec::with_capacity(document.elements.len());
            for row in rows {
                if joins_rtl(&row) {
                    let row = row.finish();
                    context_lines.push(OcrLine {
                        text: row.text,
                        bounds: row.bounds,
                        quad: row.quad,
                        confidence_milli: row.confidence_milli,
                        ocr_readings_disagree: row.ocr_readings_disagree,
                    });
                } else {
                    context_lines.extend(row.parts.iter().map(|part| OcrLine {
                        text: part.text.clone(),
                        bounds: part.bounds,
                        quad: part.quad,
                        confidence_milli: part.confidence_milli,
                        ocr_readings_disagree: part.ocr_readings_disagree,
                    }));
                }
            }
            let context = reconstruct_lines(&context_lines, min_confidence_milli)?;
            document.text = context.text;
            document.blocks = context.blocks;
        }
    }
    Ok(document)
}

fn reconstruct_lines(
    lines: &[OcrLine],
    min_confidence_milli: u16,
) -> Result<ReconstructedText, OcrFailureKind> {
    let mut accepted = lines
        .iter()
        .enumerate()
        .filter_map(|(index, source)| {
            let text = source.text.trim();
            (source.confidence_milli >= min_confidence_milli && !text.is_empty()).then_some(
                AcceptedLine {
                    index,
                    text,
                    source,
                    reading_bounds: source.bounds,
                },
            )
        })
        .collect::<Vec<_>>();
    if accepted.is_empty() {
        return Err(OcrFailureKind::NoText);
    }

    // A coherently tilted document needs deskewed reading order as well as
    // deskewed row grouping. Keep the physical rectangles/quads untouched.
    let mut angles = accepted
        .iter()
        .filter_map(|line| {
            line.source
                .quad
                .filter(|quad| quad.is_within(line.source.bounds))
                .map(|quad| {
                    let frame = QuadFrame::new(quad);
                    frame.y.atan2(frame.x)
                })
        })
        .collect::<Vec<_>>();
    angles.sort_by(f64::total_cmp);
    if let Some(&angle) = angles.get(angles.len() / 2) {
        let coherent = angles
            .iter()
            .filter(|other| (**other - angle).abs() <= 5_f64.to_radians())
            .count();
        if coherent * 2 >= accepted.len() && angle.abs() > 1_f64.to_radians() {
            let (y, x) = angle.sin_cos();
            let frame = QuadFrame { x, y };
            for line in &mut accepted {
                if let Some(quad) = line
                    .source
                    .quad
                    .filter(|quad| quad.is_within(line.source.bounds))
                {
                    let (left, top, right, bottom) = frame.extent(quad);
                    line.reading_bounds = PhysicalRect {
                        x: left.floor() as i32,
                        y: top.floor() as i32,
                        width: (right.ceil() - left.floor()).max(1.0) as u32,
                        height: (bottom.ceil() - top.floor()).max(1.0) as u32,
                    };
                }
            }
        }
    }

    let median_height = median(
        accepted
            .iter()
            .map(|line| line.reading_bounds.height.max(1)),
    );
    let median_width = median(accepted.iter().map(|line| line.reading_bounds.width.max(1)));
    let column_tolerance = i64::from((median_height * 3).max(median_width * 2 / 5));

    accepted.sort_by_key(|line| (line.reading_bounds.x, line.reading_bounds.y, line.index));
    let mut columns: Vec<Column<'_>> = Vec::new();
    for line in accepted.iter().copied() {
        let target = columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.accepts(line, column_tolerance))
            .min_by_key(|(_, column)| i64::from(line.reading_bounds.x).abs_diff(column.anchor_x()))
            .map(|(index, _)| index);
        if let Some(index) = target {
            columns[index].push(line);
        } else {
            columns.push(Column::new(line));
        }
    }
    order_columns(&mut columns);

    let paragraph_gap = i64::from(median_height) * 7 / 5;
    let spellings = accepted
        .iter()
        .flat_map(|line| written_words(line.text))
        .collect::<HashSet<_>>();
    let mut blocks = Vec::new();
    let mut elements = Vec::with_capacity(accepted.len());
    for column in &mut columns {
        column
            .lines
            .sort_by_key(|line| (line.reading_bounds.y, line.reading_bounds.x, line.index));
        elements.extend(column.lines.iter().map(|line| {
            ReconstructedElement {
                text: line.text.to_owned(),
                bounds: line.source.bounds,
                quad: line
                    .source
                    .quad
                    .filter(|quad| quad.is_within(line.source.bounds)),
                confidence_milli: line.source.confidence_milli,
                ocr_readings_disagree: line.source.ocr_readings_disagree,
            }
        }));
        blocks.extend(reconstruct_column(&column.lines, paragraph_gap, &spellings));
    }
    let text = blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.trim().is_empty() {
        return Err(OcrFailureKind::NoText);
    }

    let confidence_total = accepted
        .iter()
        .map(|line| u64::from(line.source.confidence_milli))
        .sum::<u64>();
    let average_confidence_milli =
        u16::try_from(confidence_total / u64::try_from(accepted.len()).unwrap_or(1))
            .unwrap_or(u16::MAX);
    Ok(ReconstructedText {
        text,
        blocks,
        elements,
        accepted_line_count: accepted.len(),
        average_confidence_milli,
    })
}

fn reconstruct_column(
    lines: &[AcceptedLine<'_>],
    paragraph_gap: i64,
    spellings: &HashSet<&str>,
) -> Vec<ReconstructedBlock> {
    let column_spellings = lines
        .iter()
        .flat_map(|line| written_words(line.text))
        .collect::<HashSet<_>>();
    let mut blocks = Vec::new();
    let mut current: Option<ReconstructedBlockBuilder> = None;
    let mut previous: Option<AcceptedLine<'_>> = None;
    for (index, line) in lines.iter().enumerate() {
        let begins_lexical_pair = lines
            .get(index + 1)
            .is_some_and(|next| hyphenated_word(line.text, next.text).is_some());
        let starts_paragraph = previous.is_some_and(|previous| {
            let previous_bottom = i64::from(previous.reading_bounds.y)
                .saturating_add(i64::from(previous.reading_bounds.height));
            let vertical_gap =
                i64::from(line.reading_bounds.y).saturating_sub(previous_bottom) > paragraph_gap;
            let structural_boundary = starts_list_item(line.text)
                || labeled_field_value(line.text).is_some()
                || labeled_field_value(previous.text) == Some("");
            let dense_block_limit = current.as_ref().is_some_and(|block| {
                block.line_count >= MAX_DENSE_BLOCK_LINES
                    || (begins_lexical_pair && block.line_count + 1 >= MAX_DENSE_BLOCK_LINES)
            });
            vertical_gap || structural_boundary || dense_block_limit
        });
        if starts_paragraph && let Some(block) = current.take() {
            blocks.push(block.finish());
        }
        let new_block = current.is_none();
        let block = current.get_or_insert_with(|| ReconstructedBlockBuilder::new(*line));
        if !new_block {
            let previous = previous.expect("previous line in a continuing column");
            match hyphen_at_break(
                previous.text,
                line.text,
                |word| column_spellings.contains(word),
                |word| spellings.contains(word),
            ) {
                Some(hyphen) => hyphen.apply(&mut block.text),
                None => block.text.push('\n'),
            }
            block.include(*line);
        }
        block.text.push_str(line.text);
        previous = Some(*line);
    }
    if let Some(block) = current {
        blocks.push(block.finish());
    }
    blocks
}

fn starts_list_item(text: &str) -> bool {
    let text = text.trim_start();
    if ["- ", "• ", "‣ ", "◦ ", "▪ ", "– ", "— "]
        .iter()
        .any(|marker| text.starts_with(marker))
    {
        return true;
    }
    let number = text.strip_prefix('(').unwrap_or(text);
    let digits = number.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=3).contains(&digits) {
        return false;
    }
    let after_number = &number[digits..];
    let body = if text.starts_with('(') {
        after_number.strip_prefix(')')
    } else {
        after_number
            .strip_prefix('.')
            .or_else(|| after_number.strip_prefix(')'))
    };
    // Requiring a space distinguishes a numbered item from a decimal.
    body.is_some_and(|body| body.starts_with(char::is_whitespace))
}

fn labeled_field_value(text: &str) -> Option<&str> {
    let (label, value) = text.trim_start().split_once([':', '：'])?;
    let label = label.trim_end();
    let first = label.chars().next()?;
    if !first.is_alphabetic()
        || first.is_lowercase()
        || label.chars().count() > 36
        || label.split_whitespace().count() > 5
        || label.chars().any(|character| {
            !character.is_alphabetic()
                && !character.is_whitespace()
                && !matches!(character, '-' | '/')
        })
    {
        return None;
    }
    Some(value.trim())
}

struct ReconstructedBlockBuilder {
    text: String,
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
    confidence_total: u64,
    line_count: u64,
}

impl ReconstructedBlockBuilder {
    fn new(line: AcceptedLine<'_>) -> Self {
        let bounds = line.source.bounds;
        Self {
            text: String::new(),
            left: i64::from(bounds.x),
            top: i64::from(bounds.y),
            right: i64::from(bounds.x).saturating_add(i64::from(bounds.width)),
            bottom: i64::from(bounds.y).saturating_add(i64::from(bounds.height)),
            confidence_total: u64::from(line.source.confidence_milli),
            line_count: 1,
        }
    }

    fn include(&mut self, line: AcceptedLine<'_>) {
        let bounds = line.source.bounds;
        self.left = self.left.min(i64::from(bounds.x));
        self.top = self.top.min(i64::from(bounds.y));
        self.right = self
            .right
            .max(i64::from(bounds.x).saturating_add(i64::from(bounds.width)));
        self.bottom = self
            .bottom
            .max(i64::from(bounds.y).saturating_add(i64::from(bounds.height)));
        self.confidence_total = self
            .confidence_total
            .saturating_add(u64::from(line.source.confidence_milli));
        self.line_count = self.line_count.saturating_add(1);
    }

    fn finish(self) -> ReconstructedBlock {
        ReconstructedBlock {
            text: self.text,
            bounds: rust_protocol::PhysicalRect {
                x: i32::try_from(self.left).unwrap_or(i32::MIN),
                y: i32::try_from(self.top).unwrap_or(i32::MIN),
                width: u32::try_from(self.right.saturating_sub(self.left)).unwrap_or(u32::MAX),
                height: u32::try_from(self.bottom.saturating_sub(self.top)).unwrap_or(u32::MAX),
            },
            confidence_milli: u16::try_from(self.confidence_total / self.line_count.max(1))
                .unwrap_or(u16::MAX),
        }
    }
}

enum HyphenAtBreak {
    Visible,
    Discretionary,
}

impl HyphenAtBreak {
    fn apply(self, text: &mut String) {
        if matches!(self, Self::Discretionary) {
            text.pop();
        }
    }
}

fn written_words(line: &str) -> impl Iterator<Item = &str> {
    line.split(|character: char| {
        !character.is_alphabetic() && !matches!(character, '-' | '\u{2010}')
    })
    .filter(|word| !word.is_empty())
}

fn hyphenated_word<'a>(previous: &'a str, next: &'a str) -> Option<(&'a str, char, &'a str)> {
    let previous = previous.trim_end();
    let hyphen = previous.chars().next_back()?;
    let prefix = previous
        .strip_suffix(hyphen)
        .filter(|_| matches!(hyphen, '-' | '\u{2010}' | '\u{00AD}'))?;
    let left = prefix
        .rsplit(|character: char| !character.is_alphabetic())
        .next()
        .unwrap_or_default();
    let right = next
        .trim_start()
        .split(|character: char| !character.is_alphabetic())
        .next()?;
    (!left.is_empty()
        && !left.chars().any(char::is_uppercase)
        && right
            .starts_with(|character: char| character.is_alphabetic() && !character.is_uppercase()))
    .then_some((left, hyphen, right))
}

fn hyphen_at_break(
    previous: &str,
    next: &str,
    written_in_column: impl FnOnce(&str) -> bool,
    written_with_hyphen: impl FnOnce(&str) -> bool,
) -> Option<HyphenAtBreak> {
    let (left, mark, right) = hyphenated_word(previous, next)?;
    // A visible mark needs an unbroken example from the same column. A
    // written example with the hyphen still makes that replacement ambiguous.
    if mark == '\u{00AD}'
        || (written_in_column(&format!("{left}{right}"))
            && !written_with_hyphen(&format!("{left}{mark}{right}")))
    {
        return Some(HyphenAtBreak::Discretionary);
    }
    Some(HyphenAtBreak::Visible)
}

fn median(values: impl Iterator<Item = u32>) -> u32 {
    let mut values = values.collect::<Vec<_>>();
    values.sort_unstable();
    values[values.len() / 2]
}
