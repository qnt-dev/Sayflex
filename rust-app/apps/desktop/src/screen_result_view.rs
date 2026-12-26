use std::{
    any::Any,
    borrow::Cow,
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Weak},
};

use rust_ocr_engine::is_russian_read_more_label;
use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::{BlockCompletion, PhysicalQuad, PhysicalRect, ScreenBlockId};
use slint::{
    ComponentHandle, Image, Model, ModelRc, ModelTracker, Rgba8Pixel, SharedPixelBuffer, VecModel,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::screen_geometry::{OrientedBox, repair_oriented};
use crate::screen_inpaint::{
    GlyphMetrics, InkAnchor, PixelRect, anchored_overlap_ink, background_gap_between_lines,
    glyph_metrics, has_detailed_background, horizontal_word_band, is_plain_background,
    is_plain_outside_text, lower_ink_inside_upper_padding, repaired_pixels_with_owned_overlap,
    single_line_glyph_metrics, upper_ink_inside_lower_padding,
};
use crate::screen_result::{ScreenResultSnapshot, overlapping_caption_fragments};
use crate::screen_source_warning::faded_ending_preview;
use crate::{
    ScreenBlockOverlay, ScreenConnectorOverlay, ScreenTranslationWindow, ScreenWarningOcclusion,
};

const MIN_FONT_SIZE: f32 = 12.0;
const MAX_FONT_SIZE: f32 = 120.0;
type LayoutRect = (f32, f32, f32, f32);
const TEXT_HORIZONTAL_PADDING: f32 = 8.0;
// The overflow badge takes the same space in TranslatedLabel in screen_translation.slint.
const OVERFLOW_PREVIEW_HORIZONTAL_PADDING: f32 = TEXT_HORIZONTAL_PADDING + 18.0;
const TEXT_VERTICAL_PADDING: f32 = 2.0;
const MAX_IMAGE_SCALE: f32 = 1.0;
/// Share of a label's height that a neighbour's line box may cover: the
/// leading above and below the glyphs.
const LEADING_OVERLAP: f32 = 0.25;
const MAX_BASELINE_SHIFT: f32 = 10.0;
/// Step-downs from the source's own type size before the translation wraps.
const FONT_LADDER: [f32; 6] = [1.0, 0.94, 0.88, 0.82, 0.76, 0.7];
/// A translation may run this much wider than its source when nothing else
/// is in the way.
const WIDTH_ALLOWANCE: f32 = 1.05;
/// Width given to the measurer for a line that must not wrap.
const UNBOUNDED_WIDTH: f32 = 100_000.0;
const REGULAR_WEIGHT: i32 = 560;
const BOLD_WEIGHT: i32 = 700;
/// Median stroke run over the em size from which the source reads as bold,
/// and the fewest pixels that can (anti-aliasing spreads a thin stem over
/// two).
const BOLD_STROKE_RATIO: f32 = 0.11;
const BOLD_STROKE_MINIMUM: f32 = 3.0;
/// The labels' font (Segoe UI): capital height, x-height and the ascent's
/// share of the line height, in ems.
const CAPITAL_HEIGHT: f32 = 0.70;
const X_HEIGHT: f32 = 0.52;
const ASCENT_SHARE: f32 = 0.811;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultViewMode {
    Translation,
    Original,
    Dual,
    OnImage,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScreenResultWindowMode {
    pinned: bool,
}

#[cfg(test)]
impl ScreenResultWindowMode {
    pub(crate) fn new(pinned: bool) -> Self {
        Self { pinned }
    }

    pub(crate) fn topmost(self) -> bool {
        self.pinned
    }
}

pub(crate) fn preserve_editor_on_snapshot_refresh(
    editor_visible: bool,
    image_available: bool,
) -> bool {
    editor_visible && image_available
}

impl ResultViewMode {
    fn from_ui(value: i32) -> Self {
        match value {
            1 => Self::Original,
            2 => Self::Dual,
            3 => Self::OnImage,
            _ => Self::Translation,
        }
    }

    fn as_ui(self) -> i32 {
        match self {
            Self::Translation => 0,
            Self::Original => 1,
            Self::Dual => 2,
            Self::OnImage => 3,
        }
    }
}

pub(crate) fn visible_mode(requested: ResultViewMode, pixels_available: bool) -> ResultViewMode {
    if requested == ResultViewMode::OnImage && !pixels_available {
        ResultViewMode::Translation
    } else {
        requested
    }
}

pub(crate) fn visible_ui_mode(requested: i32, pixels_available: bool) -> i32 {
    visible_mode(ResultViewMode::from_ui(requested), pixels_available).as_ui()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockLayoutInput {
    pub(crate) block_id: ScreenBlockId,
    pub(crate) source: String,
    pub(crate) translation: String,
    pub(crate) bounds: CropLocalRect,
    pub(crate) fragments: Vec<CropLocalRect>,
    pub(crate) quad: Option<PhysicalQuad>,
    pub(crate) fragment_quads: Vec<PhysicalQuad>,
    pub(crate) complete: bool,
    pub(crate) confidence_milli: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropPixelSize {
    width: u32,
    height: u32,
}

impl CropPixelSize {
    pub(crate) fn from_screen_rect(rect: PhysicalRect) -> Self {
        Self {
            width: rect.width,
            height: rect.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropLocalRect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl CropLocalRect {
    pub(crate) fn from_ocr_bounds(bounds: PhysicalRect) -> Self {
        Self {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        }
    }

    fn to_ocr_bounds(self) -> PhysicalRect {
        PhysicalRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BlockLayout {
    pub(crate) block_id: ScreenBlockId,
    pub(crate) source: String,
    pub(crate) translation: String,
    pub(crate) display_translation: String,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) source_x: f32,
    pub(crate) source_y: f32,
    pub(crate) source_width: f32,
    pub(crate) source_height: f32,
    pub(crate) source_quad: Option<PhysicalQuad>,
    pub(crate) low_confidence: bool,
    cut_source_line: Option<PhysicalRect>,
    pub(crate) replace_source: bool,
    pub(crate) placed: bool,
    pub(crate) dual_pair: bool,
    pub(crate) callout: bool,
    pub(crate) not_placeable: bool,
    pub(crate) editable_source: bool,
    pub(crate) overflow: bool,
    pub(crate) font_size: f32,
    pub(crate) bold: bool,
    /// The source text's own colours, when the picture shows them.
    pub(crate) angle: f32,
    pub(crate) source_ink: Option<[u8; 3]>,
    pub(crate) source_background: Option<[u8; 3]>,
    placed_in_margin: bool,
    text_lines: Vec<(LayoutRect, String)>,
    reflowed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MaskLayout {
    pub(crate) block_id: ScreenBlockId,
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConnectorLayout {
    pub(crate) block_id: ScreenBlockId,
    pub(crate) start_x: f32,
    pub(crate) start_y: f32,
    pub(crate) end_x: f32,
    pub(crate) end_y: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScreenResultLayoutPlan {
    pub(crate) blocks: Vec<BlockLayout>,
    pub(crate) image_width: f32,
    pub(crate) image_height: f32,
    pub(crate) content_width: u32,
    pub(crate) content_height: u32,
    pub(crate) viewport_height: u32,
    pub(crate) masks: Vec<MaskLayout>,
    pub(crate) oriented_masks: Vec<PhysicalQuad>,
    pub(crate) connectors: Vec<ConnectorLayout>,
    pub(crate) unplaceable_rows: Vec<ScreenBlockId>,
    source_fragments: Vec<Vec<LayoutRect>>,
    mask_left_limits: std::collections::HashMap<ScreenBlockId, i64>,
    plain_text_masks: Vec<(PixelRect, [u8; 3])>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LogicalWorkArea {
    pub(crate) width: f32,
    pub(crate) height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LogicalTextSize {
    pub(crate) width: f32,
    pub(crate) height: f32,
}

pub(crate) trait ScreenTextMeasurer {
    fn measure(&self, text: &str, width: f32, font_size: f32, bold: bool) -> LogicalTextSize;

    /// The source glyphs of one block. They depend on the picture and on the
    /// recognized geometry only, so they stay valid while translations arrive.
    fn source_glyphs(
        &self,
        frame: &RgbaFrame,
        rect: PixelRect,
        reach: (i64, i64),
        single_line: bool,
    ) -> Option<GlyphMetrics> {
        measure_source_glyphs(frame, rect, reach, single_line)
    }
}

fn measure_source_glyphs(
    frame: &RgbaFrame,
    rect: PixelRect,
    reach: (i64, i64),
    single_line: bool,
) -> Option<GlyphMetrics> {
    if single_line {
        single_line_glyph_metrics(frame, rect, reach)
    } else {
        glyph_metrics(frame, rect, reach)
    }
}

type SourceGlyphsKey = ([i64; 4], (i64, i64), bool);
type TextSizeKey = (String, u32, u32, bool);

#[derive(Default)]
struct Measurements {
    source_glyphs: RefCell<HashMap<SourceGlyphsKey, Option<GlyphMetrics>>>,
    text_sizes: RefCell<HashMap<TextSizeKey, LogicalTextSize>>,
    /// Sizes of the previous layout. Those that the next one does not use are
    /// dropped, or every partial translation would leave its own behind.
    earlier_text_sizes: RefCell<HashMap<TextSizeKey, LogicalTextSize>>,
}

impl Measurements {
    fn start_layout(&self) {
        self.earlier_text_sizes.replace(self.text_sizes.take());
    }
}

struct SlintScreenTextMeasurer<'a> {
    window: &'a ScreenTranslationWindow,
    measured: &'a Measurements,
}

impl ScreenTextMeasurer for SlintScreenTextMeasurer<'_> {
    fn measure(&self, text: &str, width: f32, font_size: f32, bold: bool) -> LogicalTextSize {
        let width = width.max(1.0);
        let font_size = font_size.max(MIN_FONT_SIZE);
        let key = (text.to_owned(), width.to_bits(), font_size.to_bits(), bold);
        if let Some(size) = self.measured.text_sizes.borrow().get(&key) {
            return *size;
        }
        let earlier = self.measured.earlier_text_sizes.borrow_mut().remove(&key);
        let size = earlier.unwrap_or_else(|| {
            self.window.set_measure_text(text.into());
            self.window.set_measure_width(width);
            self.window.set_measure_font_size(font_size);
            self.window
                .set_measure_font_weight(if bold { BOLD_WEIGHT } else { REGULAR_WEIGHT });
            LogicalTextSize {
                width: self.window.get_measured_text_width(),
                height: self.window.get_measured_text_height(),
            }
        });
        self.measured.text_sizes.borrow_mut().insert(key, size);
        size
    }

    fn source_glyphs(
        &self,
        frame: &RgbaFrame,
        rect: PixelRect,
        reach: (i64, i64),
        single_line: bool,
    ) -> Option<GlyphMetrics> {
        let area = [rect.left, rect.top, rect.right, rect.bottom];
        *self
            .measured
            .source_glyphs
            .borrow_mut()
            .entry((area, reach, single_line))
            .or_insert_with(|| measure_source_glyphs(frame, rect, reach, single_line))
    }
}

/// What a window shows, and what that was computed from. A translation refreshes
/// its window many times a second; only what changed is computed again.
///
/// It lives in the row model of the window, so it ends together with the rows
/// whose text it repeats. It holds no pixels: the pictures stay in the window
/// alone, where closing the result and the retention limit clear them.
#[derive(Default)]
struct RenderCache {
    frame: Weak<RgbaFrame>,
    scale_factor: f32,
    measured: Measurements,
    layout: Option<RenderedLayout>,
    repair: Option<Repair>,
}

#[derive(PartialEq)]
struct LayoutInputs {
    crop_size: CropPixelSize,
    blocks: Vec<BlockLayoutInput>,
    projection: ResultViewMode,
    work_area: LogicalWorkArea,
    pixel_to_logical: f32,
}

struct RenderedLayout {
    inputs: LayoutInputs,
    plan: ScreenResultLayoutPlan,
    backgrounds: Vec<Option<[u8; 3]>>,
}

struct Repair {
    inputs: RepairInputs,
    failed_quads: Vec<PhysicalQuad>,
}

impl RenderCache {
    fn take(window: &ScreenTranslationWindow, frame: Option<&Arc<RgbaFrame>>) -> Self {
        let frame = frame.map_or_else(Weak::new, Arc::downgrade);
        let scale_factor = window.window().scale_factor();
        window
            .get_screen_blocks()
            .as_any()
            .downcast_ref::<SnapshotRows>()
            .map(|rows| rows.cache.take())
            .filter(|cache| {
                Weak::ptr_eq(&cache.frame, &frame) && cache.scale_factor == scale_factor
            })
            .unwrap_or_else(|| Self {
                frame,
                scale_factor,
                ..Self::default()
            })
    }
}

struct SnapshotRows {
    rows: VecModel<ScreenBlockOverlay>,
    cache: RefCell<RenderCache>,
}

impl Model for SnapshotRows {
    type Data = ScreenBlockOverlay;

    fn row_count(&self) -> usize {
        self.rows.row_count()
    }

    fn row_data(&self, row: usize) -> Option<Self::Data> {
        self.rows.row_data(row)
    }

    fn set_row_data(&self, row: usize, data: Self::Data) {
        self.rows.set_row_data(row, data);
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        self.rows.model_tracker()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
struct ApproximateTextMeasurer;

#[cfg(test)]
impl ScreenTextMeasurer for ApproximateTextMeasurer {
    fn measure(&self, text: &str, width: f32, font_size: f32, _bold: bool) -> LogicalTextSize {
        let glyph_width = font_size * 0.56;
        let natural_width = text.chars().count() as f32 * glyph_width;
        let lines = (natural_width / width.max(1.0)).ceil().max(1.0);
        LogicalTextSize {
            width: natural_width.min(width),
            height: lines * font_size * 1.35,
        }
    }
}

pub(crate) fn translation_needs_visual_replacement(source: &str, translation: &str) -> bool {
    let source = source.trim();
    let translation = translation.trim();
    if source.is_empty()
        || translation.is_empty()
        || source.to_lowercase() == translation.to_lowercase()
    {
        return false;
    }
    source.chars().any(char::is_alphabetic)
}

#[cfg(test)]
pub(crate) fn layout_blocks(
    crop: CropPixelSize,
    viewport_width: u32,
    viewport_height: u32,
    blocks: &[BlockLayoutInput],
) -> Vec<BlockLayout> {
    plan_screen_result_layout(
        crop,
        blocks,
        ResultViewMode::OnImage,
        LogicalWorkArea {
            width: viewport_width as f32 + 32.0,
            height: viewport_height as f32 + 70.0,
        },
        &ApproximateTextMeasurer,
    )
    .blocks
}

#[cfg(test)]
pub(crate) fn plan_screen_result_layout(
    crop: CropPixelSize,
    blocks: &[BlockLayoutInput],
    projection: ResultViewMode,
    work_area: LogicalWorkArea,
    measurer: &dyn ScreenTextMeasurer,
) -> ScreenResultLayoutPlan {
    plan_screen_result_layout_with_frame(crop, blocks, projection, work_area, measurer, None)
}

#[cfg(test)]
pub(crate) fn plan_screen_result_layout_with_frame(
    crop: CropPixelSize,
    blocks: &[BlockLayoutInput],
    projection: ResultViewMode,
    work_area: LogicalWorkArea,
    measurer: &dyn ScreenTextMeasurer,
    frame: Option<&rust_platform_windows::screen_capture::RgbaFrame>,
) -> ScreenResultLayoutPlan {
    plan_screen_result_layout_for_display(crop, blocks, projection, work_area, measurer, frame, 1.0)
}

fn plan_screen_result_layout_for_display(
    crop: CropPixelSize,
    blocks: &[BlockLayoutInput],
    projection: ResultViewMode,
    work_area: LogicalWorkArea,
    measurer: &dyn ScreenTextMeasurer,
    frame: Option<&rust_platform_windows::screen_capture::RgbaFrame>,
    pixel_to_logical: f32,
) -> ScreenResultLayoutPlan {
    let native_width = crop.width as f32 * pixel_to_logical;
    let native_height = crop.height as f32 * pixel_to_logical;
    let fitted = fitted_image_size(crop, work_area, pixel_to_logical);
    let fitted_viewport_height = fitted.1.ceil() as u32;
    // Keep dense text sharp when the whole capture fits across the window.
    // The viewport can scroll vertically while the image stays at its original
    // scale. Base this on OCR geometry so partial replies cannot change zoom.
    let native_scale = frame.is_some()
        && native_width <= work_area.width - 32.0
        && native_height.round() > fitted_viewport_height as f32
        && native_height <= fitted_viewport_height as f32 * 1.15
        && blocks.windows(12).any(|column| {
            column.windows(2).all(|pair| {
                let [above, below] = [&pair[0], &pair[1]];
                below.bounds.x.abs_diff(column[0].bounds.x) <= 8
                    && below.bounds.y > above.bounds.y
                    && i64::from(below.bounds.y) - pixel_rect(above.bounds).bottom <= 12
            })
        });
    let (image_width, image_height) = if native_scale {
        (native_width, native_height)
    } else {
        fitted
    };
    let mut plan = ScreenResultLayoutPlan {
        blocks: Vec::new(),
        image_width,
        image_height,
        content_width: image_width.ceil() as u32,
        content_height: image_height.ceil() as u32,
        viewport_height: fitted_viewport_height,
        masks: Vec::new(),
        oriented_masks: Vec::new(),
        connectors: Vec::new(),
        unplaceable_rows: Vec::new(),
        source_fragments: Vec::new(),
        mask_left_limits: Default::default(),
        plain_text_masks: Vec::new(),
    };
    if crop.width == 0 || crop.height == 0 || image_width == 0.0 || image_height == 0.0 {
        return plan;
    }
    let scale_x = image_width / crop.width as f32;
    let scale_y = image_height / crop.height as f32;
    let viewport = (image_width, image_height);
    let overlay_mode = matches!(projection, ResultViewMode::OnImage | ResultViewMode::Dual);
    let leading = if projection == ResultViewMode::Dual {
        0.0
    } else {
        LEADING_OVERLAP
    };
    let line_boxes = source_line_boxes(blocks, frame.filter(|_| overlay_mode));
    let source_fragments = line_boxes
        .iter()
        .map(|lines| {
            lines
                .iter()
                .map(|&rect| scale_pixel_rect(rect, scale_x, scale_y, viewport))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let preserve_source = blocks
        .iter()
        .zip(&line_boxes)
        .map(|(block, lines)| {
            overlay_mode
                && block.complete
                && translation_needs_visual_replacement(&block.source, &block.translation)
                && ((crate::screen_result::is_grouped_caption_text(&block.source)
                    && block.quad.is_none()
                    && block.fragment_quads.len() == 2
                    && matches!(block.fragments.as_slice(), [upper, lower] if
                        overlapping_caption_fragments(upper.to_ocr_bounds(), lower.to_ocr_bounds())))
                    || frame.is_some_and(|image| {
                        lines.iter().any(|&line| has_detailed_background(image, line))
                    }))
        })
        .collect::<Vec<_>>();
    let mut pending_rows = Vec::new();
    let mut attached_captions = Vec::new();
    let mut review_paragraphs = Vec::new();
    let continuation_links = blocks
        .iter()
        .filter(|block| is_russian_read_more_label(&block.source))
        .collect::<Vec<_>>();
    for (index, block) in blocks.iter().enumerate() {
        let source = scale_rect(block.bounds, scale_x, scale_y, viewport);
        let last_fragment = block
            .fragments
            .last()
            .copied()
            .unwrap_or(block.bounds)
            .to_ocr_bounds();
        let cut_source_line = frame.and_then(|frame| {
            continuation_links.iter().find_map(|link| {
                if link.block_id == block.block_id {
                    return None;
                }
                faded_ending_preview(
                    frame,
                    last_fragment,
                    link.bounds.to_ocr_bounds(),
                    &link.source,
                )
            })
        });
        let replace_source = overlay_mode
            && block.complete
            && translation_needs_visual_replacement(&block.source, &block.translation);
        let mut row = BlockLayout {
            block_id: block.block_id.clone(),
            source: block.source.clone(),
            translation: block.translation.clone(),
            display_translation: mark_source_continuation(
                block.translation.clone(),
                block.complete && cut_source_line.is_some(),
            ),
            x: source.0,
            y: source.1,
            width: source.2,
            height: source.3,
            source_x: source.0,
            source_y: source.1,
            source_width: source.2,
            source_height: source.3,
            source_quad: block.quad,
            low_confidence: block.confidence_milli < 650,
            cut_source_line,
            replace_source,
            placed: false,
            dual_pair: false,
            callout: false,
            not_placeable: overlay_mode && !block.complete,
            editable_source: overlay_mode
                && block.complete
                && !replace_source
                && block.source.chars().any(char::is_alphabetic),
            overflow: false,
            font_size: MIN_FONT_SIZE,
            bold: false,
            angle: 0.0,
            source_ink: None,
            source_background: None,
            placed_in_margin: false,
            text_lines: Vec::new(),
            reflowed: false,
        };
        if preserve_source[index] {
            row.replace_source = false;
            row.not_placeable = true;
            plan.unplaceable_rows.push(row.block_id.clone());
            plan.blocks.push(row);
            continue;
        }
        let short_caption = |row: &BlockLayout| {
            line_boxes[index].len() == 1
                && (2..=20).contains(&block.source.chars().count())
                && block.source.chars().all(char::is_alphabetic)
                && !row.display_translation.contains(['\r', '\n'])
                && row.display_translation.chars().count() <= 32
        };
        let mut horizontal_band = None;
        if replace_source
            && let Some(oriented) = block.quad.and_then(OrientedBox::new)
            && oriented.angle.abs() >= 2.0
        {
            place_oriented_block(
                &mut row,
                block,
                oriented,
                (scale_x, scale_y),
                projection,
                measurer,
                frame,
            );
            if row.overflow
                || !label_is_clear(
                    source,
                    index,
                    None,
                    &source_fragments,
                    &plan.blocks,
                    leading,
                )
            {
                row.placed = false;
                let nearly_horizontal = |quad: PhysicalQuad| {
                    let [a, b, c, d] = quad.points;
                    let width = a.x.abs_diff(b.x).min(d.x.abs_diff(c.x));
                    let jitter = if width >= 48 { 3 } else { 2 };
                    a.y.abs_diff(b.y) <= jitter && d.y.abs_diff(c.y) <= jitter
                };
                if projection == ResultViewMode::OnImage
                    && line_boxes[index].len() == 1
                    && adjacent_unchanged_value(block, blocks.get(index + 1)).is_none()
                    && block.quad.is_some_and(nearly_horizontal)
                    && block.fragment_quads.iter().copied().all(nearly_horizontal)
                {
                    horizontal_band =
                        frame.and_then(|f| horizontal_word_band(f, line_boxes[index][0]));
                }
                if horizontal_band.is_none() {
                    // Its text fits, but erasing the source would cover
                    // another block. Look for a caption after the layout is fixed.
                    if projection == ResultViewMode::OnImage
                        && !row.overflow
                        && !block.quad.is_some_and(nearly_horizontal)
                        && short_caption(&row)
                    {
                        attached_captions.push(index);
                    }
                    row.replace_source = false;
                    row.overflow = true;
                    row.not_placeable = true;
                    plan.unplaceable_rows.push(row.block_id.clone());
                    plan.blocks.push(row);
                    continue;
                }
                (row.x, row.y, row.width, row.height) = source;
                row.angle = 0.0;
            } else {
                plan.oriented_masks
                    .extend(if block.fragment_quads.is_empty() {
                        block.quad.into_iter().collect::<Vec<_>>()
                    } else {
                        block.fragment_quads.clone()
                    });
                plan.blocks.push(row);
                continue;
            }
        }
        if replace_source {
            // The source glyphs, when the picture is at hand, set the size,
            // weight and colour of the translation and where it starts.
            let line_boxes = &line_boxes[index];
            let measure_bounds = horizontal_band.unwrap_or_else(|| match line_boxes.as_slice() {
                [line] => *line,
                _ => pixel_rect(block.bounds),
            });
            let metrics = frame.and_then(|frame| {
                let reach = horizontal_reach(index, blocks);
                measurer.source_glyphs(frame, measure_bounds, reach, line_boxes.len() == 1)
            });
            let presented = mark_source_continuation(
                presented_translation(&block.source, &block.translation),
                cut_source_line.is_some(),
            );
            row.display_translation.clone_from(&presented);
            // A stroke wider than two whole glyph cores on nonuniform artwork
            // cannot safely identify which pixels belong to this short label.
            if short_caption(&row)
                && frame.zip(metrics.as_ref()).is_some_and(|(frame, metrics)| {
                    metrics.stroke > 2.0 * (metrics.core.1 - metrics.core.0) as f32
                        && !is_plain_outside_text(
                            frame,
                            metrics.extent,
                            metrics.background,
                            &[measure_bounds],
                        )
                })
                && blocks.iter().enumerate().any(|(other, kept)| {
                    index != other
                        && kept.complete
                        && kept.source.trim() == kept.translation.trim()
                        && source_fragments[other]
                            .iter()
                            .any(|&rect| shares_source_ink_band(source, rect))
                })
            {
                if projection == ResultViewMode::OnImage {
                    attached_captions.push(index);
                }
                row.replace_source = false;
                row.overflow = true;
                row.not_placeable = true;
                plan.unplaceable_rows.push(row.block_id.clone());
                plan.blocks.push(row);
                continue;
            }
            if let Some(left) = metrics.as_ref().and_then(|m| m.repair_left_limit) {
                plan.mask_left_limits.insert(block.block_id.clone(), left);
            }
            let em = source_em(&block.source, block.bounds, metrics.as_ref());
            let preferred = (em * scale_y).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
            let glyphs = metrics.as_ref().map_or(source, |metrics| {
                scale_pixel_rect(metrics.extent, scale_x, scale_y, viewport)
            });
            row.bold = metrics.as_ref().is_some_and(|metrics| {
                metrics.stroke >= (em * BOLD_STROKE_RATIO).max(BOLD_STROKE_MINIMUM)
            });
            row.source_ink = metrics.as_ref().map(|metrics| metrics.ink);
            row.source_background = metrics.as_ref().map(|metrics| metrics.background);
            // Check this word's verified band up to the measured text end.
            let mut free_right = metrics.as_ref().map_or(0, |m| m.free_right);
            if let (Some(band), Some(frame), Some(m)) = (horizontal_band, frame, metrics.as_ref())
                && !m.continues.1
            {
                let width = measurer
                    .measure(&presented, UNBOUNDED_WIDTH, MIN_FONT_SIZE, row.bold)
                    .width;
                let left = (glyphs.0 - TEXT_HORIZONTAL_PADDING / 2.0).max(0.0);
                let end = ((left + width + TEXT_HORIZONTAL_PADDING) / scale_x).ceil() as i64;
                free_right = crate::screen_inpaint::verified_word_right(
                    frame,
                    band,
                    free_right,
                    end,
                    m.background,
                );
            }
            let adjacent_value = adjacent_unchanged_value(block, blocks.get(index + 1))
                .map(|value| (value, &blocks[index + 1]));
            let value_rect = adjacent_value
                .map(|(_, value)| scale_rect(value.bounds, scale_x, scale_y, viewport));
            let placement_for = |ignored| {
                Placement::new(
                    index,
                    &source_fragments,
                    source,
                    metrics.as_ref().map(|metrics| Glyphs {
                        rect: glyphs,
                        baseline: metrics.core.1 as f32 * scale_y,
                        continues_right: metrics.continues.1,
                        free_right: free_right as f32 * scale_x,
                    }),
                    viewport,
                    projection == ResultViewMode::Dual,
                    ignored,
                )
            };
            let mut placement = placement_for(None);
            if let Some(value) = value_rect {
                placement.right = placement.right.min(value.0 - 2.0).max(placement.x + 1.0);
                placement.growth_right = placement.growth_right.min(value.0 - 2.0);
            }
            let place = |row: &BlockLayout, placement: &Placement, ignored| {
                let text = projected_text(row, projection);
                let clear_of_other_rows = |rect, skipped_source| {
                    label_is_clear(
                        rect,
                        index,
                        skipped_source,
                        &source_fragments,
                        &plan.blocks,
                        leading,
                    )
                };
                let accepts = |rect| {
                    clear_of_other_rows(rect, ignored)
                        && (projection != ResultViewMode::OnImage
                            || line_boxes.len() != 1
                            || frame.zip(metrics.as_ref()).is_none_or(|(frame, metrics)| {
                                vertical_extension_is_plain(
                                    frame,
                                    rect,
                                    source,
                                    (scale_x, scale_y),
                                    metrics.background,
                                )
                            }))
                };
                let primary = in_place_candidate(
                    &text, placement, viewport, preferred, row.bold, measurer, &accepts,
                );
                if primary.2 || projection != ResultViewMode::OnImage || value_rect.is_some() {
                    return primary;
                }
                let Some((frame, metrics)) = frame.zip(metrics.as_ref()) else {
                    return primary;
                };
                if line_boxes.len() == 1 {
                    if text.contains(['\r', '\n']) {
                        return primary;
                    }
                    // The previous line already has a mask to erase its source.
                    // Its new label and every other source still limit this line.
                    if let Some(previous) = plan.blocks.last()
                        && previous.placed
                        && previous.replace_source
                        && !previous.overflow
                        && previous.angle == 0.0
                        && previous.source_y < source.1
                        && source_fragments[index - 1]
                            .iter()
                            .any(|&fragment| rectangles_overlap(source, fragment))
                        && let Some(rect) = single_line(
                            &text,
                            placement,
                            viewport,
                            MIN_FONT_SIZE,
                            row.bold,
                            measurer,
                            &|rect| {
                                rect.1 >= source.1
                                    && rect.1 + rect.3 <= source.1 + source.3 + 0.5
                                    && clear_of_other_rows(rect, Some(index - 1))
                            },
                        )
                    {
                        return (Some(rect), MIN_FONT_SIZE, true);
                    }
                    if let Some(rect) = measured_single_line(
                        &text,
                        placement,
                        viewport,
                        MIN_FONT_SIZE,
                        row.bold,
                        measurer,
                    )
                    .and_then(|rect| {
                        fit_between_neighbours(
                            rect,
                            placement,
                            viewport.1,
                            label_obstacles(index, ignored, &source_fragments, &plan.blocks),
                        )
                    })
                    .filter(|&rect| accepts(rect))
                    {
                        return (Some(rect), MIN_FONT_SIZE, true);
                    }
                    return primary;
                }
                placement_in_plain_space(
                    &text,
                    placement,
                    viewport,
                    row.bold,
                    measurer,
                    metrics.continues.1,
                    &|rect, (x, y, width, height)| {
                        accepts(rect)
                            && is_plain_background(
                                frame,
                                PixelRect {
                                    left: (x / scale_x).floor() as i64,
                                    top: (y / scale_y).floor() as i64,
                                    right: ((x + width) / scale_x).ceil() as i64,
                                    bottom: ((y + height) / scale_y).ceil() as i64,
                                },
                                metrics.background,
                            )
                    },
                )
                .map_or(primary, |rect| (Some(rect), MIN_FONT_SIZE, true))
            };
            // A failed oriented label must not alter the normal placement of
            // later rows. Try its verified horizontal baseline in the late pass.
            let (mut rect, mut font_size, mut fitted) = if horizontal_band.is_some() {
                (None, MIN_FONT_SIZE, false)
            } else {
                place(&row, &placement, None)
            };
            let mut merged_value = None;
            // Keep a nearby unchanged number in the screenshot when the label
            // leaves it visible. If an edit already includes that value, mask
            // the original even when the shorter label does not overlap it.
            if let (Some((value, value_block)), Some(value_rect)) = (adjacent_value, value_rect) {
                let includes_value = translation_ends_with_value(&block.translation, value);
                if !fitted || includes_value {
                    if !includes_value {
                        row.display_translation = format!("{presented} {value}");
                    }
                    let combined = place(&row, &placement_for(Some(index + 1)), Some(index + 1));
                    if combined.2 {
                        (rect, font_size, fitted) = combined;
                        merged_value = Some((value_block, value_rect));
                    } else {
                        row.display_translation.clone_from(&presented);
                        if includes_value && fitted {
                            merged_value = Some((value_block, value_rect));
                        }
                    }
                }
            }
            let fringe = metrics.as_ref().and_then(|m| {
                (m.extent.left < measure_bounds.left
                    || m.extent.right > measure_bounds.right
                    || m.extent.top < measure_bounds.top
                    || m.extent.bottom > measure_bounds.bottom)
                    .then_some(glyphs)
            });
            if !fitted
                && projection == ResultViewMode::OnImage
                && (1..=4).contains(&line_boxes.len())
                && value_rect.is_none()
                && metrics.is_some()
                && (horizontal_band.is_some()
                    || !block.fragment_quads.iter().copied().any(|quad| {
                        OrientedBox::new(quad).is_some_and(|oriented| oriented.angle.abs() >= 2.0)
                    }))
            {
                pending_rows.push((index, placement, fringe));
            }
            // DUAL needs both complete texts. A clipped preview would hide
            // the original under a label that cannot show the whole pair.
            let Some(rect) = rect.filter(|_| projection != ResultViewMode::Dual || fitted) else {
                if projection == ResultViewMode::OnImage
                    && (2..=8).contains(&line_boxes.len())
                    && block
                        .quad
                        .and_then(OrientedBox::new)
                        .is_none_or(|q| q.angle.abs() < 2.0)
                    && !block
                        .fragment_quads
                        .iter()
                        .any(|q| OrientedBox::new(*q).is_some_and(|b| b.angle.abs() >= 2.0))
                    && let Some(link) = blocks.get(index + 1)
                    && link.complete
                    && link.source == link.translation
                    && is_russian_read_more_label(&link.source)
                {
                    review_paragraphs.push((index, placement));
                }
                row.replace_source = false;
                row.not_placeable = true;
                row.overflow = true;
                plan.unplaceable_rows.push(row.block_id.clone());
                plan.blocks.push(row);
                continue;
            };
            if let Some((value_block, value_rect)) = merged_value {
                plan.masks.push(MaskLayout {
                    block_id: value_block.block_id.clone(),
                    x: value_rect.0,
                    y: value_rect.1,
                    width: value_rect.2,
                    height: value_rect.3,
                });
            }
            row.x = rect.0;
            row.y = rect.1;
            row.width = rect.2;
            row.height = rect.3;
            row.font_size = font_size;
            row.placed = true;
            row.overflow = !fitted;

            // Preserve the original glyph masks even if the new phrase is
            // shorter; the background under them is rebuilt from the picture.
            plan.masks
                .extend(source_fragments[index].iter().map(|&fragment| {
                    let mut rect = fragment;
                    if row.display_translation == presented
                        && let Some(value) = value_rect
                        && rect.0 < value.0
                    {
                        rect.2 = rect.2.min((value.0 - rect.0).max(0.0));
                    }
                    MaskLayout {
                        block_id: block.block_id.clone(),
                        x: rect.0,
                        y: rect.1,
                        width: rect.2,
                        height: rect.3,
                    }
                }));
            // Marks of the same text just outside the OCR box (quotes, a
            // closing dot, a descender) go with it instead of being left
            // behind.
            if let Some(glyphs) = fringe {
                plan.masks.push(MaskLayout {
                    block_id: block.block_id.clone(),
                    x: glyphs.0,
                    y: glyphs.1,
                    width: glyphs.2,
                    height: glyphs.3,
                });
            }
        }
        if row.not_placeable {
            plan.unplaceable_rows.push(row.block_id.clone());
        }
        plan.blocks.push(row);
    }
    plan.source_fragments = source_fragments;
    if let Some(frame) = frame {
        // Keep previously placeable paragraphs first. More constrained rows
        // may then use those final label rectangles on both sides.
        for adjust in [false, true] {
            for &(index, placement, fringe) in &pending_rows {
                if plan.blocks[index].placed
                    || plan.source_fragments[index].len() > 2
                    || (!adjust && plan.source_fragments[index].len() == 1)
                {
                    continue;
                }
                retry_between_fixed_rows(
                    &mut plan,
                    (index, placement, fringe),
                    frame,
                    (scale_x, scale_y),
                    measurer,
                    adjust,
                );
            }
        }
        for (index, placement) in review_paragraphs {
            if !plan.blocks[index].placed {
                place_review_paragraph(
                    &mut plan,
                    index,
                    placement,
                    frame,
                    (scale_x, scale_y),
                    measurer,
                );
            }
        }
        for index in attached_captions {
            attach_preserving_caption(&mut plan, index, frame, (scale_x, scale_y), measurer);
        }
        // A margin label can let a neighbouring retry finish. Reconsider its
        // own source width once the other labels have their final positions.
        for &(index, placement, fringe) in &pending_rows {
            if plan.blocks[index].placed_in_margin {
                retry_between_fixed_rows(
                    &mut plan,
                    (index, placement, fringe),
                    frame,
                    (scale_x, scale_y),
                    measurer,
                    true,
                );
            }
        }
        for preserved_neighbours in [false, true] {
            for count in (2..=4).rev() {
                for rows in pending_rows.windows(count) {
                    retry_adjacent_rows(
                        &mut plan,
                        rows,
                        frame,
                        (scale_x, scale_y),
                        measurer,
                        preserved_neighbours,
                    );
                }
            }
        }
    }
    if projection == ResultViewMode::OnImage
        && let Some(frame) = frame
    {
        reflow_plain_text_columns(
            &mut plan,
            blocks,
            &preserve_source,
            frame,
            (scale_x, scale_y),
            measurer,
        );
    }
    if matches!(projection, ResultViewMode::Dual | ResultViewMode::OnImage) {
        let mut pair_height = 0.0;
        let available_width = (work_area.width - 32.0).max(1.0);
        let beside = projection == ResultViewMode::Dual && available_width >= image_width + 320.0;
        let column_width = if beside {
            (available_width - image_width).min(480.0)
        } else {
            image_width.max(380.0).min(available_width)
        };
        for (row, block) in plan.blocks.iter_mut().zip(blocks) {
            let short_preview =
                projection == ResultViewMode::OnImage && row.overflow && row.angle == 0.0;
            if (row.not_placeable || short_preview)
                && block.complete
                && !block.translation.trim().is_empty()
            {
                row.dual_pair = true;
                row.editable_source = true;
                if projection == ResultViewMode::Dual {
                    row.not_placeable = false;
                    row.overflow = false;
                    row.display_translation = mark_source_continuation(
                        block.translation.clone(),
                        row.cut_source_line.is_some(),
                    );
                    let text = projected_text(row, projection);
                    pair_height += measurer
                        .measure(&text, (column_width - 32.0).max(1.0), 14.0, false)
                        .height
                        + 24.0;
                }
            }
        }
        if pair_height > 0.0 {
            plan.unplaceable_rows = plan
                .blocks
                .iter()
                .filter(|row| row.not_placeable)
                .map(|row| row.block_id.clone())
                .collect();
            let height = if beside {
                plan.content_width = (image_width + column_width.floor()).ceil() as u32;
                pair_height.max(image_height)
            } else {
                image_height + pair_height
            };
            // Opening a DUAL window can use the monitor's free area; the
            // live Slint column reflows independently if the user resizes it.
            plan.viewport_height = height
                .min((work_area.height - 70.0).max(fitted_viewport_height as f32))
                .ceil() as u32;
        }
    }
    plan
}

/// A dense document needs the translated paragraphs to share their available
/// space. Use this only for aligned text with a verified background.
fn reflow_plain_text_columns(
    plan: &mut ScreenResultLayoutPlan,
    blocks: &[BlockLayoutInput],
    preserve_source: &[bool],
    frame: &RgbaFrame,
    scale: (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
) {
    let horizontal = |quad: PhysicalQuad| {
        let [a, b, c, d] = quad.points;
        OrientedBox::new(quad).is_some_and(|bounds| bounds.angle.abs() < 2.0)
            || (a.y.abs_diff(b.y) <= 3
                && d.y.abs_diff(c.y) <= 3
                && a.x.abs_diff(b.x).min(d.x.abs_diff(c.x)) >= 40)
    };
    let eligible = |index: usize| {
        let block = &blocks[index];
        !preserve_source[index]
            && block.complete
            && translation_needs_visual_replacement(&block.source, &block.translation)
            && block.quad.is_none_or(horizontal)
            && block.fragment_quads.iter().copied().all(horizontal)
    };
    let mut start = 0;
    while start < blocks.len() {
        let column = &blocks[start..];
        if !eligible(start) {
            start += 1;
            continue;
        }
        let count = 1 + column
            .windows(2)
            .enumerate()
            .take_while(|(offset, pair)| {
                let [above, below] = [&pair[0], &pair[1]];
                let gap = i64::from(below.bounds.y) - pixel_rect(above.bounds).bottom;
                eligible(start + offset + 1)
                    && column[0].bounds.x.abs_diff(below.bounds.x) as f32 * scale.0 <= 8.0
                    && below.bounds.y > above.bounds.y
                    && gap as f32 * scale.1 <= 12.0
            })
            .count();
        let indices = start..start + count;
        if count >= 6
            && plan.blocks[indices.clone()]
                .iter()
                .any(|row| row.overflow || !row.placed)
        {
            reflow_plain_text_column(plan, blocks, indices.clone(), frame, scale, measurer);
        }
        start = indices.end;
    }
}

fn reflow_plain_text_column(
    plan: &mut ScreenResultLayoutPlan,
    blocks: &[BlockLayoutInput],
    indices: std::ops::Range<usize>,
    frame: &RgbaFrame,
    (scale_x, scale_y): (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
) {
    if blocks[indices.clone()]
        .iter()
        .any(|block| plan.mask_left_limits.contains_key(&block.block_id))
    {
        return;
    }
    let owned = blocks[indices.clone()]
        .iter()
        .flat_map(|block| {
            if block.fragments.is_empty() {
                std::slice::from_ref(&block.bounds)
            } else {
                &block.fragments
            }
        })
        .map(|&bounds| pixel_rect(bounds))
        .collect::<Vec<_>>();
    let Some(union) = owned.iter().copied().reduce(|a, b| PixelRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }) else {
        return;
    };
    if union.left < 0
        || union.top < 0
        || union.right > i64::from(frame.rect.width)
        || union.bottom > i64::from(frame.rect.height)
        || owned
            .iter()
            .any(|rect| rect.width() <= 0 || rect.height() <= 0)
    {
        return;
    }
    let viewport = (plan.image_width, plan.image_height);
    let other_blocks = |rect: PixelRect| {
        let layout = scale_pixel_rect(rect, scale_x, scale_y, viewport);
        plan.blocks.iter().enumerate().any(|(index, row)| {
            !indices.contains(&index)
                && (plan.source_fragments[index]
                    .iter()
                    .any(|&other| rectangles_overlap(layout, other))
                    || (row.placed
                        && rectangles_overlap(
                            layout,
                            painted_label_bounds((row.x, row.y, row.width, row.height), row.angle),
                        )))
        })
    };
    let candidate = [i64::from(frame.rect.width) - 4, union.right]
        .into_iter()
        .filter(|&right| right >= union.right)
        .find_map(|right| {
            let mut rect = PixelRect { right, ..union };
            let sample_x = if right > union.right {
                right - 1
            } else {
                union.left.checked_sub(1)?
            };
            let [r, g, b, 255] = frame.pixel(u32::try_from(sample_x).ok()?, rect.top as u32)?
            else {
                return None;
            };
            let background = [r, g, b];
            if other_blocks(rect) || !is_plain_outside_text(frame, rect, background, &owned) {
                return None;
            }
            // Borrow only consecutive rows of the same background below the text.
            let last = (rect.bottom + 32).min(i64::from(frame.rect.height));
            for top in rect.bottom..last {
                let strip = PixelRect {
                    top,
                    bottom: top + 1,
                    ..rect
                };
                if !is_plain_background(frame, strip, background) || other_blocks(strip) {
                    break;
                }
                rect.bottom = top + 1;
            }
            let (x, top, width, height) = scale_pixel_rect(rect, scale_x, scale_y, viewport);
            let mut y = top.ceil();
            let bottom = (top + height).floor();
            let text_width = width - TEXT_HORIZONTAL_PADDING;
            if text_width <= 0.0 {
                return None;
            }
            let mut positions = Vec::with_capacity(indices.len());
            for row in &plan.blocks[indices.clone()] {
                let height = measurer
                    .measure(&row.display_translation, text_width, MIN_FONT_SIZE, false)
                    .height
                    .ceil();
                if !height.is_finite() || height <= 0.0 || y + height > bottom {
                    #[cfg(test)]
                    if std::env::var_os("SAYFLEX_SCREEN_SAMPLE_OUTPUT").is_some() {
                        eprintln!(
                            "document reflow: {:?}, width={text_width:.1}, bottom={bottom}, next={:.1}",
                            row.block_id,
                            y + height
                        );
                    }
                    return None;
                }
                positions.push((x, y, width, height));
                y += height;
            }
            Some((background, positions))
        });
    let Some((background, positions)) = candidate else {
        return;
    };
    let in_column = |id: &ScreenBlockId| {
        blocks[indices.clone()]
            .iter()
            .any(|block| &block.block_id == id)
    };
    plan.masks.retain(|mask| !in_column(&mask.block_id));
    plan.unplaceable_rows.retain(|id| !in_column(id));
    plan.connectors.retain(|line| !in_column(&line.block_id));
    plan.oriented_masks.retain(|quad| {
        !blocks[indices.clone()]
            .iter()
            .any(|block| block.quad.as_ref() == Some(quad) || block.fragment_quads.contains(quad))
    });
    plan.plain_text_masks
        .extend(owned.into_iter().map(|rect| (rect, background)));
    for (row, position) in plan.blocks[indices].iter_mut().zip(positions) {
        (row.x, row.y, row.width, row.height) = position;
        row.angle = 0.0;
        row.font_size = MIN_FONT_SIZE;
        row.bold = false;
        row.source_background = Some(background);
        row.placed = true;
        row.replace_source = true;
        row.not_placeable = false;
        row.placed_in_margin = false;
        row.overflow = false;
        row.callout = false;
        row.text_lines.clear();
        row.reflowed = true;
    }
}

/// Fill the actual rows of a paragraph that ends beside a retained link.
/// One additional line can use observed background, up to the next control.
fn place_review_paragraph(
    plan: &mut ScreenResultLayoutPlan,
    index: usize,
    placement: Placement,
    frame: &RgbaFrame,
    scale: (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
) {
    let row = &plan.blocks[index];
    let Some(background) = row.source_background else {
        return;
    };
    let text = row.display_translation.trim();
    if text.len() > rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES
        || text.contains(['\r', '\n'])
        || text.is_empty()
    {
        return;
    }
    let sources = &plan.source_fragments[index];
    let Some(&last) = sources.last() else {
        return;
    };
    let link = &plan.blocks[index + 1];
    let shared =
        (last.1 + last.3).min(link.source_y + link.source_height) - last.1.max(link.source_y);
    if shared * 2.0 < last.3.min(link.source_height)
        || (last.0 + last.2 - link.source_x).abs() > last.3 / 2.0
    {
        return;
    }
    let to_pixels = |(x, y, w, h): LayoutRect| PixelRect {
        left: (x / scale.0).floor() as i64,
        top: (y / scale.1).floor() as i64,
        right: ((x + w) / scale.0).ceil() as i64,
        bottom: ((y + h) / scale.1).ceil() as i64,
    };
    let owned = sources.iter().copied().map(to_pixels).collect::<Vec<_>>();
    let obstacles =
        label_obstacles(index, None, &plan.source_fragments, &plan.blocks).collect::<Vec<_>>();
    let line = measurer
        .measure("Ag", UNBOUNDED_WIDTH, MIN_FONT_SIZE, row.bold)
        .height;
    if !line.is_finite() || line <= 0.0 {
        return;
    }
    let x = placement.x;
    let right = (row.source_x + row.source_width + 2.0 * line).min(plan.image_width - 2.0);
    let natural = placement.label_top(line).floor();
    let mut widths = std::collections::HashMap::new();
    let mut measured_width = |start: usize, end: usize| {
        *widths.entry((start, end)).or_insert_with(|| {
            measurer
                .measure(&text[start..end], UNBOUNDED_WIDTH, MIN_FONT_SIZE, row.bold)
                .width
        })
    };
    let mut fit = |first_y| {
        let mut remaining = text;
        let mut result = Vec::new();
        for i in 0..=sources.len() {
            let y = first_y + i as f32 * line;
            let height = line + TEXT_VERTICAL_PADDING;
            if y < 0.0 || y + height > plan.image_height {
                return None;
            }
            let end = obstacles
                .iter()
                .filter(|&&(ox, oy, ow, oh)| ox + ow > x && oy < y + height && oy + oh > y)
                .fold(right, |end, &(ox, _, _, _)| end.min(ox - 2.0));
            // A rule or button may have no OCR block. Stop at the first
            // column with foreground outside this paragraph's source masks.
            let band = to_pixels((x, y, end - x, height));
            let end = (band.left..band.right)
                .find(|&left| {
                    !is_plain_outside_text(
                        frame,
                        PixelRect {
                            left,
                            right: left + 1,
                            ..band
                        },
                        background,
                        &owned,
                    )
                })
                .map_or(end, |column| end.min(column as f32 * scale.0));
            let available = end - x - TEXT_HORIZONTAL_PADDING;
            if available <= 0.0 {
                return None;
            }
            let ends = remaining
                .match_indices(char::is_whitespace)
                .map(|(at, _)| at)
                .chain(std::iter::once(remaining.len()))
                .collect::<Vec<_>>();
            let start = text.len() - remaining.len();
            let fits = ends.partition_point(|&at| measured_width(start, start + at) <= available);
            let end = *ends.get(fits.checked_sub(1)?)?;
            let words = remaining[..end].trim_end();
            if words.is_empty() {
                return None;
            }
            let width = measured_width(start, start + words.len()) + TEXT_HORIZONTAL_PADDING;
            let rect = (x, y, width, height);
            if !is_plain_outside_text(frame, to_pixels(rect), background, &owned) {
                return None;
            }
            result.push((rect, words.to_owned()));
            remaining = remaining[end..].trim_start();
            if remaining.is_empty() {
                return Some(result);
            }
        }
        None
    };
    let Some(lines) =
        (0..=(line * LEADING_OVERLAP).floor() as i32).find_map(|shift| fit(natural - shift as f32))
    else {
        return;
    };
    let (first, _) = &lines[0];
    let (last, _) = &lines[lines.len() - 1];
    let row = &mut plan.blocks[index];
    (row.x, row.y, row.width, row.height) = (
        first.0,
        first.1,
        lines.iter().map(|(r, _)| r.2).fold(0.0, f32::max),
        last.1 + last.3 - first.1,
    );
    row.text_lines = lines;
    row.font_size = MIN_FONT_SIZE;
    row.placed = true;
    row.replace_source = true;
    row.overflow = false;
    row.not_placeable = false;
    plan.unplaceable_rows.retain(|id| id != &row.block_id);
    plan.masks
        .extend(sources.iter().map(|&(x, y, width, height)| MaskLayout {
            block_id: row.block_id.clone(),
            x,
            y,
            width,
            height,
        }));
}

fn shares_source_ink_band(source: LayoutRect, other: LayoutRect) -> bool {
    rectangles_overlap(source, other)
        && (source.1 + source.3).min(other.1 + other.3) - source.1.max(other.1)
            > allowed_vertical_overlap(source.3, other.3, LEADING_OVERLAP)
}

// A single detected line can sit on artwork. An enlarged label must leave
// any graphics above and below that line untouched, even if OCR found no text there.
fn vertical_extension_is_plain(
    frame: &RgbaFrame,
    (x, y, width, height): LayoutRect,
    (_, source_top, _, source_height): LayoutRect,
    (scale_x, scale_y): (f32, f32),
    background: [u8; 3],
) -> bool {
    let source_bottom = source_top + source_height;
    let clear = |top: f32, bottom: f32| {
        is_plain_background(
            frame,
            PixelRect {
                left: (x / scale_x).floor() as i64,
                right: ((x + width) / scale_x).ceil() as i64,
                top: (top / scale_y).floor() as i64,
                bottom: (bottom / scale_y).ceil() as i64,
            },
            background,
        )
    };
    (y >= source_top - 0.5 || clear(y, source_top))
        && (y + height <= source_bottom + 0.5 || clear(source_bottom, y + height))
}

/// Keep both pieces of a graphic when its label overlaps retained text.
/// Its adjacent caption and short leader must fit entirely on observed, solid
/// page background. Neither the source pixels nor the canvas bounds change.
fn attach_preserving_caption(
    plan: &mut ScreenResultLayoutPlan,
    index: usize,
    frame: &RgbaFrame,
    scale: (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
) {
    let row = &plan.blocks[index];
    let source = (
        row.source_x,
        row.source_y,
        row.source_width,
        row.source_height,
    );
    let mut overlaps_kept = false;
    for (other, kept) in plan.blocks.iter().enumerate() {
        if index == other
            || kept.placed
            || kept.not_placeable
            || kept.source.trim() != kept.translation.trim()
            || !plan.source_fragments[other]
                .iter()
                .any(|&rect| shares_source_ink_band(source, rect))
        {
            continue;
        }
        let name = kept.source.trim();
        let detail = row.source.trim();
        // A lower-case word touching the acronym on the same graphic is a
        // continuation of its name. A detached translation of just that word
        // reads as an unrelated caption under a logo.
        if kept.source_y <= row.source_y
            && (2..=6).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_uppercase())
            && !detail.is_empty()
            && detail.chars().all(char::is_lowercase)
        {
            return;
        }
        overlaps_kept = true;
    }
    if !overlaps_kept {
        return;
    }
    let font = (source.3 * 0.3).clamp(MIN_FONT_SIZE, 18.0);
    let measured = measurer.measure(&row.display_translation, UNBOUNDED_WIDTH, font, false);
    let (width, height) = (
        (measured.width + TEXT_HORIZONTAL_PADDING).ceil(),
        (measured.height + TEXT_VERTICAL_PADDING).ceil(),
    );
    if !width.is_finite()
        || !height.is_finite()
        || width <= TEXT_HORIZONTAL_PADDING
        || height <= TEXT_VERTICAL_PADDING
    {
        return;
    }
    let centre = (source.1 + source.3 / 2.0).round();
    let top = (centre - height / 2.0).floor();
    let pad = 2.0;
    let leader = 14.0;
    let area_width = width + leader + 2.0 * pad;
    let view_width = plan.image_width;
    if top < pad || top + height + pad > plan.image_height || area_width > view_width {
        return;
    }
    let obstacles =
        label_obstacles(index, None, &plan.source_fragments, &plan.blocks).collect::<Vec<_>>();
    let to_pixel = |v: f32, s: f32| (v / s).floor() as u32;
    let middle_row = to_pixel(centre, scale.1);
    let edges = [
        frame.pixel(0, middle_row),
        frame.pixel(frame.rect.width - 1, middle_row),
    ];
    // Try equal distances on both sides before looking further away.
    for gap in 0..=source.3.min(64.0).floor() as i32 {
        for right in [true, false] {
            let edge = if right { source.0 + source.2 } else { source.0 };
            let left = if right {
                edge.ceil() + gap as f32
            } else {
                edge.floor() - gap as f32 - area_width
            };
            if left < 0.0 || left + area_width > view_width {
                continue;
            }
            let area = (left, top - pad, area_width, height + 2.0 * pad);
            let start = if right {
                left + pad
            } else {
                left + area_width - pad
            };
            let end = if right {
                start + leader
            } else {
                start - leader
            };
            let route = (start.min(edge), centre - 1.0, (edge - start).abs(), 2.0);
            if obstacles
                .iter()
                .any(|&r| rectangles_overlap(area, r) || rectangles_overlap(route, r))
                || plan.connectors.iter().any(|line| {
                    let r = (
                        line.start_x.min(line.end_x),
                        line.start_y - 1.0,
                        (line.end_x - line.start_x).abs(),
                        2.0,
                    );
                    rectangles_overlap(area, r) || rectangles_overlap(route, r)
                })
            {
                continue;
            }
            let x0 = to_pixel(left, scale.0);
            let x1 = ((left + area_width) / scale.0).ceil() as u32;
            let y0 = to_pixel(area.1, scale.1);
            let y1 = ((area.1 + area.3) / scale.1).ceil() as u32;
            let Some(pixel @ [red, green, blue, 255]) = frame.pixel(x0, y0) else {
                continue;
            };
            if !edges.contains(&Some(pixel))
                || !(y0..y1).all(|y| (x0..x1).all(|x| frame.pixel(x, y) == Some(pixel)))
            {
                continue;
            }
            let row = &mut plan.blocks[index];
            (row.x, row.y, row.width, row.height) =
                (if right { end } else { end - width }, top, width, height);
            row.angle = 0.0;
            row.bold = false;
            row.font_size = font;
            row.source_ink = None;
            row.source_background = Some([red, green, blue]);
            row.callout = true;
            row.placed = true;
            row.not_placeable = false;
            row.overflow = false;
            plan.unplaceable_rows.retain(|id| id != &row.block_id);
            plan.connectors.push(ConnectorLayout {
                block_id: row.block_id.clone(),
                start_x: start,
                start_y: centre,
                end_x: end,
                end_y: centre,
            });
            return;
        }
    }
}

/// Retry a missing label after the ordinary layout has fixed its neighbours.
/// An accepted retry never moves an existing label.
fn retry_between_fixed_rows(
    plan: &mut ScreenResultLayoutPlan,
    pending_row: (usize, Placement, Option<LayoutRect>),
    frame: &RgbaFrame,
    scale: (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
    adjust: bool,
) {
    let (index, placement, fringe) = pending_row;
    let row = &plan.blocks[index];
    let Some(background) = row.source_background else {
        return;
    };
    let text = &row.display_translation;
    let viewport = (plan.image_width, plan.image_height);
    let to_pixels = |(x, y, w, h): LayoutRect| PixelRect {
        left: (x / scale.0).floor() as i64,
        top: (y / scale.1).floor() as i64,
        right: ((x + w) / scale.0).ceil() as i64,
        bottom: ((y + h) / scale.1).ceil() as i64,
    };
    let clear = |rect, ignored_source| {
        label_is_clear(
            rect,
            index,
            ignored_source,
            &plan.source_fragments,
            &plan.blocks,
            LEADING_OVERLAP,
        )
    };
    let single = plan.source_fragments[index].len() == 1;
    let revisiting_margin = row.placed_in_margin;
    let anchored = (|| {
        let fixed = |row: &BlockLayout| {
            row.placed && row.replace_source && !row.overflow && row.angle == 0.0
        };
        if !index
            .checked_sub(1)
            .and_then(|i| plan.blocks.get(i))
            .is_some_and(fixed)
            || !plan.blocks.get(index + 1).is_some_and(fixed)
        {
            return None;
        }
        let line = measurer
            .measure("Ag", UNBOUNDED_WIDTH, MIN_FONT_SIZE, row.bold)
            .height;
        let last_line = *plan.source_fragments[index].last()?;
        let next_line = *plan.source_fragments[index + 1].first()?;
        let rect @ (x, y, width, height) = if single {
            if text.contains(['\r', '\n']) || (next_line.1 - placement.bottom).abs() > 0.5 {
                return None;
            }
            // The next source is already erased. Its actual translated
            // label, every other source, and the current OCR bounds still apply.
            let measure = |placement: &Placement| {
                measured_single_line(text, placement, viewport, MIN_FONT_SIZE, row.bold, measurer)
            };
            let rect = measure(&placement).or_else(|| {
                if !adjust {
                    return None;
                }
                let rect = measure(&Placement {
                    right: (last_line.0 + 3.0 * last_line.2).min(viewport.0),
                    ..placement
                })?;
                let needed = to_pixels(rect).right;
                let measured = (placement.right / scale.0).floor() as i64;
                let band = to_pixels(last_line);
                (crate::screen_inpaint::verified_word_right(
                    frame, band, measured, needed, background,
                ) == needed)
                    .then_some(rect)
            })?;
            let previous = &plan.blocks[index - 1];
            let after_previous = previous.y + previous.height
                - allowed_vertical_overlap(rect.3, previous.height, placement.leading_overlap());
            let shifted = (rect.0, rect.1.max(after_previous), rect.2, rect.3);
            let accepts = |candidate: LayoutRect| {
                candidate.1 + candidate.3 <= placement.top + placement.source_height + 0.5
                    && clear(candidate, Some(index + 1))
                    && (candidate.0 + candidate.2 <= placement.right + 0.5
                        || is_plain_outside_text(
                            frame,
                            to_pixels((
                                placement.right,
                                candidate.1,
                                candidate.0 + candidate.2 - placement.right,
                                candidate.3,
                            )),
                            background,
                            &[to_pixels(last_line), to_pixels(next_line)],
                        ))
            };
            [rect, shifted]
                .into_iter()
                .find(|&candidate| candidate.1 >= placement.top && accepts(candidate))
                .or_else(|| {
                    if !adjust
                        || rect.3 <= placement.source_height
                        || rect.3 - placement.source_height > 2.0 * scale.1
                    {
                        return None;
                    }
                    let next = &plan.blocks[index + 1];
                    let low = (placement.top - 2.0 * scale.1).max(after_previous).max(0.0);
                    let high = (next.y
                        + allowed_vertical_overlap(
                            rect.3,
                            next.height,
                            placement.leading_overlap(),
                        )
                        - rect.3)
                        .min(placement.top + placement.source_height + 0.5 - rect.3);
                    if low > high {
                        return None;
                    }
                    let top = (low + high) / 2.0;
                    let candidate = (rect.0, top, rect.2, rect.3);
                    if top >= placement.top || !accepts(candidate) {
                        return None;
                    }
                    let mut owned = vec![to_pixels(last_line)];
                    for &(x, y, w, h) in &plan.source_fragments[index - 1] {
                        if plan.masks.iter().any(|mask| {
                            mask.block_id == previous.block_id
                                && (mask.x, mask.y, mask.width, mask.height) == (x, y, w, h)
                        }) {
                            owned.push(to_pixels((x, y, w, h)));
                        }
                    }
                    group_background_is_verified(
                        frame,
                        to_pixels((rect.0, top, rect.2, placement.top - top)),
                        background,
                        &owned,
                    )
                    .then_some(candidate)
                })?
        } else {
            let measure = |right| {
                wrapped(
                    text,
                    &Placement {
                        right,
                        bottom: viewport.1,
                        ..placement
                    },
                    viewport,
                    MIN_FONT_SIZE,
                    row.bold,
                    measurer,
                )
            };
            let mut measured = measure(placement.right)?;
            let two_lines = 2.0 * line + TEXT_VERTICAL_PADDING;
            let needs_width = adjust && measured.3 > two_lines + 0.5;
            if needs_width {
                // Keep the translation within two lines. Any extra width
                // must be observed background at the final vertical position.
                let right = (placement.right + 2.0 * placement.source_height).min(viewport.0);
                if right <= placement.right {
                    return None;
                }
                measured = measure(right)?;
                if (measured.3 - two_lines).abs() > 0.5 {
                    return None;
                }
            }
            let (x, y, w, h) = measured;
            let top = y.min(placement.bottom + line * LEADING_OVERLAP + 0.5 - h);
            if top < y
                && (!adjust
                    || y - top > line * LEADING_OVERLAP
                    || top < placement.top
                    || top + h > placement.top + placement.source_height)
            {
                return None;
            }
            let rect = (x, top, w, h);
            if needs_width {
                let first = *plan.source_fragments[index].first()?;
                let start = placement
                    .right
                    .min(first.0 + first.2)
                    .min(last_line.0 + last_line.2)
                    .max(x);
                if !is_plain_outside_text(
                    frame,
                    to_pixels((start, top, x + w - start, h)),
                    background,
                    &[to_pixels(first), to_pixels(last_line)],
                ) {
                    return None;
                }
            }
            clear(rect, None).then_some(rect)?
        };
        let extra = y + height - placement.bottom;
        let strip = (x, placement.bottom, width, extra);
        if extra <= 0.0
            || !rectangles_overlap(strip, next_line)
            || plan
                .source_fragments
                .iter()
                .enumerate()
                .any(|(other, lines)| {
                    other != index
                        && other != index + 1
                        && lines.iter().any(|&line| rectangles_overlap(strip, line))
                })
        {
            return None;
        }
        // The final source row and the next block's first source row are
        // both erased. Every other pixel in the added strip must be plain.
        is_plain_outside_text(
            frame,
            to_pixels(strip),
            background,
            &[to_pixels(last_line), to_pixels(next_line)],
        )
        .then_some(rect)
    })();
    // Keep the source's left edge when the wrapped label fits between its neighbours.
    let margin = if anchored.is_none() && !single && !revisiting_margin {
        single_line_in_margins(
            text,
            &placement,
            viewport,
            row.bold,
            measurer,
            &|rect| clear(rect, None),
            &|rect| is_plain_background(frame, to_pixels(rect), background),
        )
    } else {
        None
    };
    let Some((x, y, width, height)) = anchored.or(margin) else {
        return;
    };
    place_recovered_row(plan, index, (x, y, width, height), fringe, margin.is_some());
}

fn retry_adjacent_rows(
    plan: &mut ScreenResultLayoutPlan,
    rows: &[(usize, Placement, Option<LayoutRect>)],
    frame: &RgbaFrame,
    scale: (f32, f32),
    measurer: &dyn ScreenTextMeasurer,
    preserved_neighbours: bool,
) {
    if !(2..=4).contains(&rows.len()) {
        return;
    }
    let (first, group_top, _) = rows[0];
    let (last, group_tail, _) = rows[rows.len() - 1];
    let group = first..=last;
    let group_bottom = group_tail.top + group_tail.source_height;
    let fixed = |index| {
        plan.blocks.get(index).is_some_and(|row: &BlockLayout| {
            row.placed && row.replace_source && !row.overflow && row.angle == 0.0
        })
    };
    let boundary = |index: usize| {
        fixed(index)
            || (preserved_neighbours
                && plan
                    .blocks
                    .get(index)
                    .is_some_and(|row| !row.placed && !row.translation.trim().is_empty()))
    };
    if first == 0
        || !boundary(first - 1)
        || !boundary(last + 1)
        || rows.iter().any(|&(index, _, _)| {
            let row = &plan.blocks[index];
            row.placed && !row.overflow
        })
        || rows.windows(2).any(|pair| {
            let (first, above, _) = pair[0];
            let (second, below, _) = pair[1];
            second != first + 1
                || (above.x - below.x).abs() > TEXT_HORIZONTAL_PADDING
                || below.top <= above.top
                || below.top > above.top + above.source_height
        })
    {
        return;
    }
    let to_pixels = |(x, y, w, h): LayoutRect| PixelRect {
        left: (x / scale.0).floor() as i64,
        top: (y / scale.1).floor() as i64,
        right: ((x + w) / scale.0).ceil() as i64,
        bottom: ((y + h) / scale.1).ceil() as i64,
    };
    // The unresolved source rows are erased together. An existing neighbour's
    // padding is reusable only where its original fragment already has a mask.
    let mut owned: Vec<_> = plan.source_fragments[group.clone()]
        .iter()
        .flatten()
        .copied()
        .map(to_pixels)
        .collect();
    for index in [first - 1, last + 1] {
        let id = &plan.blocks[index].block_id;
        for &(x, y, w, h) in &plan.source_fragments[index] {
            if plan.masks.iter().any(|mask| {
                &mask.block_id == id && (mask.x, mask.y, mask.width, mask.height) == (x, y, w, h)
            }) {
                owned.push(to_pixels((x, y, w, h)));
            }
        }
    }
    let viewport = (plan.image_width, plan.image_height);
    let keeps_existing_rows_clear = |rect, gutter| {
        let overlaps_retained_source = plan
            .source_fragments
            .iter()
            .enumerate()
            .filter(|(index, _)| !group.contains(index) && !fixed(*index))
            .flat_map(|(_, fragments)| fragments)
            .any(|&source| rectangles_overlap(rect, source));
        !overlaps_retained_source
            && [first - 1, last + 1].into_iter().all(|index| {
                let row = &plan.blocks[index];
                !row.placed
                    || !rectangles_overlap(rect, (row.x, row.y, row.width, row.height))
                    || (rect.1 + rect.3).min(row.y + row.height) - rect.1.max(row.y) <= gutter
            })
    };
    let options = |index: usize, placement: Placement| {
        let row = &plan.blocks[index];
        let background = row.source_background?;
        let text = &row.display_translation;
        if text.contains(['\r', '\n']) {
            return None;
        }
        let line = measurer
            .measure("Ag", UNBOUNDED_WIDTH, MIN_FONT_SIZE, row.bold)
            .height;
        let same_width = wrapped(
            text,
            &Placement {
                bottom: viewport.1,
                ..placement
            },
            viewport,
            MIN_FONT_SIZE,
            row.bold,
            measurer,
        );
        let expanded_width = if placement.right + 0.5 < viewport.0 {
            wrapped(
                text,
                &Placement {
                    right: (placement.right + 4.0 * placement.source_height).min(viewport.0),
                    bottom: viewport.1,
                    ..placement
                },
                viewport,
                MIN_FONT_SIZE,
                row.bold,
                measurer,
            )
            .filter(|rect| same_width.is_none_or(|narrow| rect.3 < narrow.3))
        } else {
            None
        };
        let gutter = line * LEADING_OVERLAP;
        let pair = rows.len() == 2;
        let (band_top, band_bottom, max_lines, max_shift) = if pair {
            (
                placement.top,
                placement.top + placement.source_height,
                2.0,
                gutter,
            )
        } else {
            (group_top.top, group_bottom, 4.0, line)
        };
        let mut rects = Vec::new();
        for (x, y, w, h) in [same_width, expanded_width].into_iter().flatten() {
            if h > max_lines * line + TEXT_VERTICAL_PADDING + 0.5 {
                continue;
            }
            let low = band_top.max(y - max_shift);
            let high = (band_bottom.min(viewport.1) + 0.5 - h).min(y + max_shift);
            if low > high {
                continue;
            }
            let previous = &plan.blocks[first - 1];
            let following = &plan.blocks[last + 1];
            let edges = [
                previous.y + previous.height - gutter,
                following.y + gutter - h,
                low,
                high,
            ];
            let step = if pair { 1.0 } else { 2.0 };
            let positions = std::iter::once(y)
                .chain(
                    (1..=8).flat_map(|offset| [y - offset as f32 * step, y + offset as f32 * step]),
                )
                .chain(edges);
            for top in positions.filter(|top| (low..=high).contains(top)) {
                let rect = (x, top, w, h);
                if keeps_existing_rows_clear(rect, gutter)
                    && label_rect_is_clear(
                        rect,
                        label_obstacles_excluding(
                            index,
                            |other| group.contains(&other),
                            |other| group.contains(&other),
                            &plan.source_fragments,
                            &plan.blocks,
                        ),
                        LEADING_OVERLAP,
                    )
                    && !plan.connectors.iter().any(|line| {
                        rectangles_overlap(
                            rect,
                            (
                                line.start_x.min(line.end_x),
                                line.start_y - 1.0,
                                (line.end_x - line.start_x).abs(),
                                2.0,
                            ),
                        )
                    })
                    && group_background_is_verified(frame, to_pixels(rect), background, &owned)
                {
                    rects.push(rect);
                }
            }
        }
        Some((rects, gutter))
    };
    let mut candidates = Vec::new();
    let mut gutter = f32::INFINITY;
    for &(index, placement, _) in rows {
        let Some((rects, row_gutter)) = options(index, placement) else {
            return;
        };
        gutter = gutter.min(row_gutter);
        candidates.push(rects);
    }
    let fits_after = |upper: LayoutRect, lower: LayoutRect| {
        lower.1 > upper.1 && upper.1 + upper.3 - lower.1 <= gutter
    };
    // Discard positions that cannot be extended to the bottom of the run.
    // This keeps the search bounded while preserving each row's preferred pose.
    for index in (0..rows.len() - 1).rev() {
        let (earlier, later) = candidates.split_at_mut(index + 1);
        earlier[index].retain(|&upper| later[0].iter().any(|&lower| fits_after(upper, lower)));
    }
    let mut selected = Vec::new();
    for rects in candidates {
        let Some(rect) = rects
            .into_iter()
            .find(|&rect| selected.last().is_none_or(|&above| fits_after(above, rect)))
        else {
            return;
        };
        selected.push(rect);
    }
    plan.masks.retain(|mask| {
        !rows
            .iter()
            .any(|&(index, _, _)| plan.blocks[index].block_id == mask.block_id)
    });
    for (&(index, _, fringe), rect) in rows.iter().zip(selected) {
        place_recovered_row(plan, index, rect, fringe, false);
    }
}

fn group_background_is_verified(
    frame: &RgbaFrame,
    rect: PixelRect,
    measured: [u8; 3],
    owned: &[PixelRect],
) -> bool {
    if is_plain_outside_text(frame, rect, measured, owned) {
        return true;
    }
    if measured != [measured[0]; 3] {
        return false;
    }
    // Adjacent antialiased glyphs can darken the measured paper color. Try an
    // observed neutral from the candidate's outside edge, then verify every
    // unowned pixel at the original tolerance.
    let x = rect.right - 1;
    (rect.top..rect.bottom)
        .filter(|&y| {
            !owned.iter().any(|region| {
                (region.left..region.right).contains(&x) && (region.top..region.bottom).contains(&y)
            })
        })
        .find_map(|y| match frame.pixel(x as u32, y as u32) {
            Some([color, green, blue, 255])
                if color == green && color == blue && color.abs_diff(measured[0]) <= 16 =>
            {
                Some([color; 3])
            }
            _ => None,
        })
        .is_some_and(|background| is_plain_outside_text(frame, rect, background, owned))
}

fn place_recovered_row(
    plan: &mut ScreenResultLayoutPlan,
    index: usize,
    (x, y, width, height): LayoutRect,
    fringe: Option<LayoutRect>,
    placed_in_margin: bool,
) {
    let row = &mut plan.blocks[index];
    let revisiting_margin = row.placed_in_margin;
    (row.x, row.y, row.width, row.height) = (x, y, width, height);
    row.font_size = MIN_FONT_SIZE;
    row.placed = true;
    row.replace_source = true;
    row.not_placeable = false;
    row.overflow = false;
    row.placed_in_margin = placed_in_margin;
    if revisiting_margin {
        return;
    }
    plan.unplaceable_rows.retain(|id| id != &row.block_id);
    plan.masks.extend(
        plan.source_fragments[index]
            .iter()
            .copied()
            .chain(fringe)
            .map(|(x, y, width, height)| MaskLayout {
                block_id: row.block_id.clone(),
                x,
                y,
                width,
                height,
            }),
    );
}

fn single_line_in_margins(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
    accepts: &impl Fn(LayoutRect) -> bool,
    plain: &impl Fn(LayoutRect) -> bool,
) -> Option<LayoutRect> {
    if text.contains(['\r', '\n']) {
        return None;
    }
    let measured = measurer.measure(text, UNBOUNDED_WIDTH, MIN_FONT_SIZE, bold);
    let x = viewport.0 - measured.width - TEXT_HORIZONTAL_PADDING;
    let shift = placement.x - x;
    if x < 0.0 || !(0.0 < shift && shift <= 2.0 * measured.height) || placement.right >= viewport.0
    {
        return None;
    }
    let shifted = Placement {
        x,
        right: viewport.0,
        ..*placement
    };
    single_line(
        text,
        &shifted,
        viewport,
        MIN_FONT_SIZE,
        bold,
        measurer,
        &|rect| {
            rect.1 >= placement.top
                && rect.1 + rect.3 <= placement.top + placement.source_height
                && accepts(rect)
                && plain((x, rect.1, shift, rect.3))
                && plain((
                    placement.right,
                    rect.1,
                    viewport.0 - placement.right,
                    rect.3,
                ))
        },
    )
}

fn place_oriented_block(
    row: &mut BlockLayout,
    block: &BlockLayoutInput,
    oriented: OrientedBox,
    scale: (f32, f32),
    projection: ResultViewMode,
    measurer: &dyn ScreenTextMeasurer,
    frame: Option<&rust_platform_windows::screen_capture::RgbaFrame>,
) {
    // Use one actual line for glyph metrics. A paragraph's tall envelope is
    // never interpreted as the height of one enormous font.
    let line = block
        .fragment_quads
        .first()
        .copied()
        .and_then(OrientedBox::new)
        .unwrap_or(oriented);
    let patch = frame.and_then(|frame| line.rectified(frame, 8));
    let line_bounds = CropLocalRect {
        x: 8,
        y: 8,
        width: line.width.ceil() as u32,
        height: line.height.ceil() as u32,
    };
    let metrics = patch.as_ref().and_then(|patch| {
        glyph_metrics(
            patch,
            pixel_rect(line_bounds),
            (8, 8 + i64::from(line_bounds.width)),
        )
    });
    let em = source_em(&block.source, line_bounds, metrics.as_ref());
    row.bold = metrics
        .as_ref()
        .is_some_and(|m| m.stroke >= (em * BOLD_STROKE_RATIO).max(BOLD_STROKE_MINIMUM));
    row.source_ink = metrics.as_ref().map(|m| m.ink);
    row.source_background = metrics.as_ref().map(|m| m.background).or_else(|| {
        patch
            .as_ref()
            .and_then(|patch| crate::screen_inpaint::ring_median(patch, pixel_rect(line_bounds)))
    });
    row.display_translation = mark_source_continuation(
        presented_translation(&block.source, &block.translation),
        row.cut_source_line.is_some(),
    );
    row.x = oriented.x * scale.0;
    row.y = oriented.y * scale.1;
    row.width = (oriented.width * scale.0).max(1.0);
    row.height = (oriented.height * scale.1).max(1.0);
    row.angle = oriented.angle;
    let text = projected_text(row, projection);
    let text_width = (row.width - TEXT_HORIZONTAL_PADDING).max(1.0);
    let text_height = (row.height - TEXT_VERTICAL_PADDING).max(1.0);
    let fits = |font| {
        let size = measurer.measure(&text, text_width, font, row.bold);
        // Slint reports intrinsic (unwrapped) preferred width but measures
        // preferred height at the supplied wrapping width. Requiring that
        // intrinsic width to fit shrank whole paragraphs to the minimum font.
        size.width.is_finite()
            && size.height.is_finite()
            && size.height > 0.0
            && size.height <= text_height + 0.5
    };
    let mut low = MIN_FONT_SIZE;
    let mut high = (em * scale.1).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
    for _ in 0..8 {
        let mid = (low + high) * 0.5;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    row.font_size = low;
    row.placed = true;
    row.overflow = !fits(low);
}

fn pixel_rect(rect: CropLocalRect) -> PixelRect {
    let left = i64::from(rect.x);
    let top = i64::from(rect.y);
    PixelRect {
        left,
        top,
        right: left + i64::from(rect.width),
        bottom: top + i64::from(rect.height),
    }
}

fn scale_pixel_rect(
    rect: PixelRect,
    scale_x: f32,
    scale_y: f32,
    viewport: (f32, f32),
) -> LayoutRect {
    scale_rect(
        CropLocalRect {
            x: i32::try_from(rect.left).unwrap_or(i32::MAX),
            y: i32::try_from(rect.top).unwrap_or(i32::MAX),
            width: u32::try_from(rect.width()).unwrap_or(0),
            height: u32::try_from(rect.height()).unwrap_or(0),
        },
        scale_x,
        scale_y,
        viewport,
    )
}

/// How far, in capture pixels, marks beside row `index` may belong to it:
/// up to the rows on its left and right on the same line.
fn horizontal_reach(index: usize, blocks: &[BlockLayoutInput]) -> (i64, i64) {
    let row = pixel_rect(blocks[index].bounds);
    let mut reach = (0, i64::MAX);
    for (other_index, other) in blocks.iter().enumerate() {
        if other_index == index {
            continue;
        }
        let other = pixel_rect(other.bounds);
        if row.bottom.min(other.bottom) - row.top.max(other.top) <= 0 {
            continue;
        }
        if other.right <= row.left {
            reach.0 = reach.0.max(other.right);
        } else if other.left >= row.right {
            reach.1 = reach.1.min(other.left);
        }
    }
    reach
}

fn source_line_boxes(
    blocks: &[BlockLayoutInput],
    frame: Option<&RgbaFrame>,
) -> Vec<Vec<PixelRect>> {
    let mut boxes = blocks
        .iter()
        .map(|block| {
            let fragments = if block.fragments.is_empty() {
                std::slice::from_ref(&block.bounds)
            } else {
                block.fragments.as_slice()
            };
            fragments
                .iter()
                .map(|&rect| pixel_rect(rect))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let Some(frame) = frame else {
        return boxes;
    };
    let mut lines = Vec::new();
    for (block_index, (block, rects)) in blocks.iter().zip(&boxes).enumerate() {
        let tilted = |quad| OrientedBox::new(quad).is_some_and(|bounds| bounds.angle.abs() >= 2.0);
        let matching_fragment_count = block.fragment_quads.len() == rects.len();
        if block.quad.is_some_and(tilted)
            || (!matching_fragment_count && block.fragment_quads.iter().copied().any(tilted))
        {
            continue;
        }
        lines.extend(rects.iter().enumerate().filter_map(|(line_index, &rect)| {
            let line_tilted = block
                .fragment_quads
                .get(line_index)
                .copied()
                .is_some_and(tilted);
            (!line_tilted && (8..=80).contains(&rect.height()) && rect.width() >= rect.height())
                .then_some((block_index, line_index, rect))
        }));
    }
    lines.sort_unstable_by_key(|(_, _, rect)| (rect.top, rect.left));
    for (i, &(block, line, above)) in lines.iter().enumerate() {
        let below = lines[i + 1..]
            .iter()
            .take_while(|(_, _, rect)| rect.top < above.bottom)
            .find(|(_, _, rect)| {
                let short = above.height().min(rect.height());
                let horizontal_overlap = above.right.min(rect.right) - above.left.max(rect.left);
                let vertical_overlap = above.bottom - rect.top;
                rect.bottom > above.bottom
                    && vertical_overlap * 2 <= short
                    && horizontal_overlap * 2 >= above.width().min(rect.width())
            });
        if let Some(&(below_block, below_line, below)) = below
            && let Some(gap) = background_gap_between_lines(frame, above, below)
        {
            boxes[block][line].bottom = gap;
            boxes[below_block][below_line].top = boxes[below_block][below_line].top.max(gap);
        }
    }
    boxes
}

/// The em size, in capture pixels, of the font that drew the source, such
/// that the translation's capitals (or lowercase) are as tall as the
/// source's.
fn source_em(source: &str, bounds: CropLocalRect, metrics: Option<&GlyphMetrics>) -> f32 {
    match metrics {
        Some(metrics) => {
            let core = (metrics.core.1 - metrics.core.0) as f32;
            // Ink above the densest band, a quarter of it or more: the band
            // is the x-height under capitals and ascenders.
            let shelf = (metrics.core.0 - metrics.extent.top) as f32 >= core / 4.0;
            core / core_height(source, shelf)
        }
        // Without the picture: an OCR box is roughly twice its text's em.
        None => bounds.height as f32 * 0.55,
    }
}

/// What the densest band of the source's rows measures, in ems: the
/// x-height of mostly lowercase text, where the picture shows the taller
/// letters above it or the text has none; the capital height otherwise.
/// Glyphs of uncased scripts fill most of the em.
fn core_height(text: &str, shelf: bool) -> f32 {
    const ASCENDERS: &str = "bdfhkltбф";
    let letters = text
        .chars()
        .filter(|character| character.is_alphabetic())
        .collect::<Vec<_>>();
    let lowercase = letters
        .iter()
        .filter(|letter| letter.is_lowercase())
        .count();
    let cased = letters
        .iter()
        .filter(|letter| letter.is_lowercase() || letter.is_uppercase())
        .count();
    let tall = text.chars().any(|character| {
        character.is_uppercase() || character.is_ascii_digit() || ASCENDERS.contains(character)
    });
    if !letters.is_empty() && cased == 0 {
        0.88
    } else if lowercase > 0 && lowercase * 2 >= letters.len() && (shelf || !tall) {
        X_HEIGHT
    } else {
        CAPITAL_HEIGHT
    }
}

/// Mark a confirmed fade in the presentation, after keeping the translated text
/// intact in the document used for copying and editing.
fn mark_source_continuation(mut text: String, flagged: bool) -> String {
    let ending = text.trim_end();
    if flagged && !ending.is_empty() && !ending.ends_with('…') && !ending.ends_with("...") {
        text.truncate(ending.len());
        text.push('…');
    }
    text
}

/// The translation as drawn on the picture: prose follows the source casing,
/// while paths and file names preserve their exact spelling.
fn presented_translation(source: &str, translation: &str) -> String {
    let letters = source
        .chars()
        .filter(|character| character.is_alphabetic())
        .collect::<Vec<_>>();
    let capitals = letters.len() >= 2 && letters.iter().all(|letter| letter.is_uppercase());
    let text = if capitals {
        let mut upper = String::with_capacity(translation.len());
        let mut cursor = 0;
        for (start, end) in rust_app_core::text_values::technical_literal_spans(translation) {
            upper.extend(
                translation[cursor..start]
                    .chars()
                    .flat_map(char::to_uppercase),
            );
            upper.push_str(&translation[start..end]);
            cursor = end;
        }
        upper.extend(translation[cursor..].chars().flat_map(char::to_uppercase));
        upper
    } else {
        translation.to_owned()
    };
    let cyrillic = text
        .chars()
        .any(|character| matches!(character, '\u{0400}'..='\u{04ff}'));
    if !cyrillic {
        return text;
    }
    let mut presented = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    for character in text.chars() {
        let replacement = match character {
            '"' | '\u{201c}' | '\u{201d}' | '\u{201e}' => {
                if previous.is_none_or(|previous| {
                    previous.is_whitespace() || matches!(previous, '(' | '[' | '\u{ab}')
                }) {
                    '\u{ab}'
                } else {
                    '\u{bb}'
                }
            }
            other => other,
        };
        presented.push(replacement);
        previous = Some(replacement);
    }
    presented
}

#[cfg(test)]
#[test]
fn capitalized_overlay_preserves_case_sensitive_literals() {
    assert_eq!(
        presented_translation(
            "OPEN THE FILE",
            r#"Откройте /v1/openFile и "MINI KeyBoard.exe""#,
        ),
        "ОТКРОЙТЕ /v1/openFile И «MINI KeyBoard.exe»"
    );
}

/// The measured ink of a source row, in layout coordinates.
#[derive(Debug, Clone, Copy)]
struct Glyphs {
    rect: LayoutRect,
    baseline: f32,
    /// More text of the same line follows, unrecognised.
    continues_right: bool,
    /// The plain background beside the text ends here.
    free_right: f32,
}

/// Where a translation may go: from `x`, its first line on the source's
/// baseline (or on its box, `band_top` and `band_height`, without the
/// picture), no further right than `right` and no lower than `bottom`.
/// `stacked` labels (DUAL: source over translation, on a plate) start at
/// the top of the source's box instead.
#[derive(Debug, Clone, Copy)]
struct Placement {
    x: f32,
    top: f32,
    band_top: f32,
    band_height: f32,
    baseline: Option<f32>,
    right: f32,
    growth_right: f32,
    bottom: f32,
    source_height: f32,
    stacked: bool,
}

impl Placement {
    fn new(
        index: usize,
        sources: &[Vec<LayoutRect>],
        source: LayoutRect,
        glyphs: Option<Glyphs>,
        viewport: (f32, f32),
        stacked: bool,
        owned_value: Option<usize>,
    ) -> Self {
        let (x, glyph_right) = match glyphs {
            Some(Glyphs { rect, .. }) => (
                (rect.0 - TEXT_HORIZONTAL_PADDING / 2.0).max(0.0),
                rect.0 + rect.2 + TEXT_HORIZONTAL_PADDING / 2.0,
            ),
            None => (source.0, source.0 + source.2),
        };
        let band = glyphs.map_or(source, |glyphs| glyphs.rect);
        let width = (source.0 + source.2).max(glyph_right) - x;
        let mut right = match glyphs {
            // Text the OCR missed follows on the same line: stay within the
            // source's own glyphs rather than draw over it.
            Some(Glyphs {
                continues_right: true,
                ..
            }) => glyph_right,
            // Plain background beside the text takes a longer translation
            // at the source's size.
            Some(Glyphs { free_right, .. }) => (x + width * WIDTH_ALLOWANCE).max(free_right),
            None => x + width * WIDTH_ALLOWANCE,
        }
        .min(viewport.0);
        let mut growth_right = if glyphs.is_some() { right } else { viewport.0 };
        let mut bottom = viewport.1;
        for (other_index, fragments) in sources.iter().enumerate() {
            if other_index == index || Some(other_index) == owned_value {
                continue;
            }
            for &other in fragments {
                let shared_height =
                    (source.1 + source.3).min(other.1 + other.3) - source.1.max(other.1);
                if shared_height >= 0.45 * source.3.min(other.3) {
                    if other.0 >= source.0 + source.2 - 1.0 {
                        right = right.min(other.0 - 4.0);
                        growth_right = growth_right.min(other.0 - 4.0);
                    }
                } else if other.1 >= source.1 + source.3 / 2.0
                    && other.0 < right
                    && other.0 + other.2 > x
                {
                    bottom = bottom.min(other.1);
                }
            }
        }
        Self {
            x,
            top: source.1,
            band_top: band.1,
            band_height: band.3,
            baseline: glyphs.map(|glyphs| glyphs.baseline),
            right: right.max(x + 1.0),
            growth_right,
            bottom,
            source_height: source.3,
            stacked,
        }
    }

    /// Share of a label's height the next row may cover.
    fn leading_overlap(&self) -> f32 {
        if self.stacked { 0.0 } else { LEADING_OVERLAP }
    }

    /// Top of a label whose text lines are `line` high: its first baseline
    /// on the source's. Without the picture, one line of the source's
    /// height is centred on its box and a taller box is followed from its
    /// top.
    fn label_top(&self, line: f32) -> f32 {
        if self.stacked {
            return self.top;
        }
        if let Some(baseline) = self.baseline {
            return baseline - line * ASCENT_SHARE - TEXT_VERTICAL_PADDING / 2.0;
        }
        let padded = line + TEXT_VERTICAL_PADDING;
        if self.band_height <= padded {
            self.band_top + self.band_height / 2.0 - padded / 2.0
        } else {
            self.band_top
        }
    }
}

/// The source's type size first, a little smaller next, then wrapped at the
/// source's width, then smaller still. A word is cut in two only when no size
/// keeps it whole. Overlapping OCR rows are not a reason to detach a
/// translation from its source.
fn in_place_candidate(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    preferred_font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
    accepts: &impl Fn(LayoutRect) -> bool,
) -> (Option<LayoutRect>, f32, bool) {
    let fit_single_line =
        |size| single_line(text, placement, viewport, size, bold, measurer, accepts);
    let mut sizes = FONT_LADDER
        .iter()
        .map(|factor| (preferred_font_size * factor).max(MIN_FONT_SIZE))
        .collect::<Vec<_>>();
    sizes.dedup();
    for &size in &sizes {
        if let Some(rect) = fit_single_line(size) {
            return (Some(rect), size, true);
        }
    }
    let wrap = |size| {
        wrapped(text, placement, viewport, size, bold, measurer).filter(|rect| accepts(*rect))
    };
    let wrap_between_words = |size| {
        wrap(size).filter(|_| {
            let room = placement.right - placement.x - TEXT_HORIZONTAL_PADDING;
            words_stay_whole(text, room, size, bold, measurer)
        })
    };
    for &size in &sizes {
        if let Some(rect) = wrap_between_words(size) {
            return (Some(rect), size, true);
        }
    }
    let mut size = sizes.last().copied().unwrap_or(MIN_FONT_SIZE) * 0.9;
    while size > MIN_FONT_SIZE {
        if let Some(rect) = fit_single_line(size).or_else(|| wrap_between_words(size)) {
            return (Some(rect), size, true);
        }
        size *= 0.9;
    }
    if let Some(rect) = fit_single_line(MIN_FONT_SIZE).or_else(|| wrap_between_words(MIN_FONT_SIZE))
    {
        return (Some(rect), MIN_FONT_SIZE, true);
    }
    for &size in sizes.iter().chain(&[MIN_FONT_SIZE]) {
        if let Some(rect) = wrap(size) {
            return (Some(rect), size, true);
        }
    }

    // Nothing fits beside the source: grow downwards within the image.
    let source = (
        placement.x,
        placement.top,
        (placement.right - placement.x).max(1.0),
        placement.source_height,
    );
    let remaining = (
        (placement.growth_right - source.0).max(0.0),
        (placement.bottom.min(viewport.1) - source.1).max(0.0),
    );
    if let Some(rect) = grown_candidate(
        text,
        source,
        remaining,
        MIN_FONT_SIZE,
        bold,
        measurer,
        accepts,
    ) {
        return (Some(rect), MIN_FONT_SIZE, true);
    }

    // A preview must still show a readable line of translation. Otherwise
    // leave the original pixels visible and offer the complete text on demand.
    let line = measurer
        .measure("Ag", UNBOUNDED_WIDTH, MIN_FONT_SIZE, bold)
        .height;
    let lines = if placement.stacked { 2.0 } else { 1.0 };
    let minimum_preview_height = lines * line + TEXT_VERTICAL_PADDING;
    let rect = (
        source.0,
        source.1,
        source.2.min(remaining.0),
        source.3.max(minimum_preview_height).min(remaining.1),
    );
    let preview = (rect.2 > OVERFLOW_PREVIEW_HORIZONTAL_PADDING
        && rect.3 + 0.5 >= minimum_preview_height
        && accepts(rect))
    .then_some(rect)
    .filter(|rect| {
        let first = text
            .grapheme_indices(true)
            .take_while(|(_, grapheme)| !grapheme.contains(['\r', '\n']))
            .find(|(_, grapheme)| !grapheme.chars().all(char::is_whitespace));
        let Some((start, grapheme)) = first else {
            return false;
        };
        let prefix = measurer.measure(
            &text[..start + grapheme.len()],
            UNBOUNDED_WIDTH,
            MIN_FONT_SIZE,
            bold,
        );
        prefix.width > 0.0
            && prefix.width <= rect.2 - OVERFLOW_PREVIEW_HORIZONTAL_PADDING
            && prefix.height > 0.0
            && prefix.height <= rect.3 - TEXT_VERTICAL_PADDING + 0.5
    });
    (preview, MIN_FONT_SIZE, false)
}

/// A paragraph box can describe several different line widths. When the
/// usual placement fails, use only verified room alongside the actual label.
fn placement_in_plain_space(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
    limited_by_continuation: bool,
    accepts_extension: &impl Fn(LayoutRect, LayoutRect) -> bool,
) -> Option<LayoutRect> {
    if limited_by_continuation && !text.contains(['\r', '\n']) {
        let wider = Placement {
            right: viewport.0,
            ..*placement
        };
        if let Some(rect) = single_line(
            text,
            &wider,
            viewport,
            MIN_FONT_SIZE,
            bold,
            measurer,
            &|rect @ (x, y, width, height)| {
                let extra = x + width - placement.right;
                extra > 0.0 && accepts_extension(rect, (placement.right, y, extra, height))
            },
        ) {
            return Some(rect);
        }
    }

    let line_height = measurer
        .measure("Ag", UNBOUNDED_WIDTH, MIN_FONT_SIZE, bold)
        .height;
    let taller = Placement {
        bottom: (placement.bottom + line_height * placement.leading_overlap()).min(viewport.1),
        ..*placement
    };
    wrapped(text, &taller, viewport, MIN_FONT_SIZE, bold, measurer).filter(
        |&rect @ (x, y, width, height)| {
            let extra = y + height - placement.bottom;
            extra > 0.0 && accepts_extension(rect, (x, placement.bottom, width, extra))
        },
    )
}

/// Measured label on the source baseline, before checking its neighbours.
fn measured_single_line(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
) -> Option<LayoutRect> {
    let measured = measurer.measure(text, UNBOUNDED_WIDTH, font_size, bold);
    let width = measured.width + TEXT_HORIZONTAL_PADDING;
    let height = measured.height + TEXT_VERTICAL_PADDING;
    if !measured.width.is_finite()
        || !measured.height.is_finite()
        || measured.height <= 0.0
        || placement.x + width > placement.right + 0.5
        || height > viewport.1
    {
        return None;
    }
    let lines = text.lines().count().max(1) as f32;
    let y = placement
        .label_top(measured.height / lines)
        .clamp(0.0, (viewport.1 - height).max(0.0));
    Some((placement.x, y, width, height))
}

/// The text on one line (or its own explicit lines), centred on the source.
fn single_line(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
    accepts: &impl Fn(LayoutRect) -> bool,
) -> Option<LayoutRect> {
    let (x, y, width, height) =
        measured_single_line(text, placement, viewport, font_size, bold, measurer)?;
    let candidate = |top| {
        let rect = (x, top, width, height);
        let last_bottom = placement.bottom + placement.leading_overlap() * height + 0.5;
        (top + height <= last_bottom && accepts(rect)).then_some(rect)
    };
    if let Some(aligned) = candidate(y) {
        return Some(aligned);
    }
    if placement.stacked {
        return None;
    }
    // OCR boxes may have empty padding. Re-check the row above and below
    // before accepting a small correction to the baseline inside its own box.
    let top = placement.top.max(0.0);
    let bottom = (placement.top + placement.source_height).min(viewport.1);
    [1.0, 2.0, 3.0, 4.0, 6.0, 8.0, MAX_BASELINE_SHIFT]
        .into_iter()
        .flat_map(|shift| [y - shift, y + shift])
        .filter(|&shifted| shifted >= top && shifted + height <= bottom + 0.5)
        .find_map(candidate)
}

fn fit_between_neighbours(
    (x, y, width, height): LayoutRect,
    placement: &Placement,
    viewport_height: f32,
    obstacles: impl Iterator<Item = LayoutRect>,
) -> Option<LayoutRect> {
    let leading = placement.leading_overlap();
    let mut top = placement.top.max(y - MAX_BASELINE_SHIFT).max(0.0);
    let mut bottom = (placement.top + placement.source_height - height)
        .min(viewport_height - height)
        .min(placement.bottom + leading * height + 0.5 - height)
        .min(y + MAX_BASELINE_SHIFT);
    let source_middle = placement.top + placement.source_height * 0.5;
    let (mut above, mut below) = (false, false);
    for (left, other_y, other_width, other_height) in obstacles {
        if left >= x + width || left + other_width <= x {
            continue;
        }
        let allowed = allowed_vertical_overlap(height, other_height, leading);
        if height.min(other_height) <= allowed {
            continue;
        }
        // Stay on the original side of each neighbour. The two limits may
        // meet at one fractional coordinate missed by the usual pixel shifts.
        if other_y + other_height * 0.5 < source_middle {
            let limit = other_y + other_height - allowed;
            if limit >= top {
                top = limit;
                above = true;
            }
        } else {
            let limit = other_y + allowed - height;
            if limit <= bottom {
                bottom = limit;
                below = true;
            }
        }
    }
    (above && below && top <= bottom).then(|| (x, y.clamp(top, bottom), width, height))
}

/// Whether every word fits on a line of this width. Text may also break after
/// a hyphen or a slash, and Chinese and Japanese may break anywhere.
fn words_stay_whole(
    text: &str,
    width: f32,
    font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
) -> bool {
    text.split_whitespace()
        .flat_map(|word| word.split_inclusive(['-', '/']))
        .flat_map(|part| {
            part.split(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}'))
        })
        .filter(|part| !part.is_empty())
        .all(|part| {
            measurer
                .measure(part, UNBOUNDED_WIDTH, font_size, bold)
                .width
                <= width + 0.5
        })
}

/// The text wrapped within the source's width, its first line where the
/// source line was, if the lines below stay clear of the next row.
fn wrapped(
    text: &str,
    placement: &Placement,
    viewport: (f32, f32),
    font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
) -> Option<LayoutRect> {
    let available = placement.right - placement.x;
    if available <= TEXT_HORIZONTAL_PADDING {
        return None;
    }
    let text_width = available - TEXT_HORIZONTAL_PADDING;
    let measured = measurer.measure(text, text_width, font_size, bold);
    let line = measurer
        .measure("Ag", UNBOUNDED_WIDTH, font_size, bold)
        .height;
    // Slint's preferred width is unwrapped. Its height is measured at the
    // requested width, and the label's word wrap can break long words.
    let width = measured.width.min(text_width) + TEXT_HORIZONTAL_PADDING;
    let height = measured.height + TEXT_VERTICAL_PADDING;
    let y = placement.label_top(line).max(0.0);
    (measured.width.is_finite()
        && measured.height.is_finite()
        && measured.height > 0.0
        && width <= available + 0.5
        && y + height <= placement.bottom.min(viewport.1) + 0.5
        && height <= (placement.source_height * 2.2).max(2.0 * line + TEXT_VERTICAL_PADDING) + 0.5)
        .then_some((placement.x, y, width, height))
}

fn grown_candidate(
    text: &str,
    source: LayoutRect,
    available: (f32, f32),
    font_size: f32,
    bold: bool,
    measurer: &dyn ScreenTextMeasurer,
    accepts: &impl Fn(LayoutRect) -> bool,
) -> Option<LayoutRect> {
    if available.0 <= TEXT_HORIZONTAL_PADDING {
        return None;
    }
    // Five bounded measurements find a compact local box without reading or
    // searching screenshot pixels on the UI thread.
    [1.0, 1.25, 1.5, 2.0, f32::INFINITY]
        .into_iter()
        .filter_map(|growth| {
            let requested_width = (source.2 * growth).min(available.0).max(1.0);
            let text_width = requested_width - TEXT_HORIZONTAL_PADDING;
            if text_width <= 0.0 {
                return None;
            }
            let measured = measurer.measure(text, text_width, font_size, bold);
            let width = measured.width.min(text_width) + TEXT_HORIZONTAL_PADDING;
            let height = measured.height + TEXT_VERTICAL_PADDING;
            let rect = (source.0, source.1, width, height);
            (measured.width.is_finite()
                && measured.height.is_finite()
                && measured.height > 0.0
                && height <= available.1
                && accepts(rect))
            .then_some(rect)
        })
        .min_by(|left, right| {
            left.3
                .total_cmp(&right.3)
                .then_with(|| (left.2 * left.3).total_cmp(&(right.2 * right.3)))
        })
}

fn projected_text(row: &BlockLayout, projection: ResultViewMode) -> String {
    match projection {
        ResultViewMode::Dual => format!("{}\n{}", row.source, row.display_translation),
        _ => row.display_translation.clone(),
    }
}

fn scale_rect(
    rect: CropLocalRect,
    scale_x: f32,
    scale_y: f32,
    viewport: (f32, f32),
) -> (f32, f32, f32, f32) {
    let x = (rect.x as f32 * scale_x).clamp(0.0, viewport.0);
    let y = (rect.y as f32 * scale_y).clamp(0.0, viewport.1);
    let width = (rect.width as f32 * scale_x)
        .max(1.0)
        .min((viewport.0 - x).max(0.0));
    let height = (rect.height as f32 * scale_y)
        .max(1.0)
        .min((viewport.1 - y).max(0.0));
    (x, y, width, height)
}

fn adjacent_unchanged_value<'a>(
    label: &BlockLayoutInput,
    next: Option<&'a BlockLayoutInput>,
) -> Option<&'a str> {
    let value = next?;
    if !label.source.trim_end().ends_with(':')
        || !value.complete
        || value.source != value.translation
        || value.source.is_empty()
        || !value
            .source
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
    {
        return None;
    }
    let label_right = label.bounds.x + label.bounds.width as i32;
    let gap = value.bounds.x - label_right;
    let baseline = value.bounds.y - label.bounds.y;
    (-8..=20).contains(&gap).then_some(())?;
    (-6..=6)
        .contains(&baseline)
        .then_some(value.source.as_str())
}

fn translation_ends_with_value(translation: &str, value: &str) -> bool {
    let Some(prefix) = translation.trim_end().strip_suffix(value) else {
        return false;
    };
    prefix.chars().last().is_none_or(|character| {
        character.is_whitespace() || matches!(character, ':' | '=' | '(' | '[')
    })
}

fn label_obstacles<'a>(
    index: usize,
    skipped_source: Option<usize>,
    sources: &'a [Vec<LayoutRect>],
    placed: &'a [BlockLayout],
) -> impl Iterator<Item = LayoutRect> + 'a {
    label_obstacles_excluding(
        index,
        move |other| Some(other) == skipped_source,
        |_| false,
        sources,
        placed,
    )
}

fn label_obstacles_excluding<'a>(
    index: usize,
    skipped_source: impl Fn(usize) -> bool + 'a,
    skipped_label: impl Fn(usize) -> bool + 'a,
    sources: &'a [Vec<LayoutRect>],
    placed: &'a [BlockLayout],
) -> impl Iterator<Item = LayoutRect> + 'a {
    let source_bounds = sources
        .iter()
        .enumerate()
        .filter(move |(other, _)| *other != index && !skipped_source(*other))
        .flat_map(|(_, fragments)| fragments.iter().copied());
    let placed_bounds = placed
        .iter()
        .enumerate()
        .filter(move |(other, row)| *other != index && row.placed && !skipped_label(*other))
        .map(|(_, row)| {
            if row.angle == 0.0 {
                (row.x, row.y, row.width, row.height)
            } else {
                (
                    row.source_x,
                    row.source_y,
                    row.source_width,
                    row.source_height,
                )
            }
        });
    source_bounds.chain(placed_bounds)
}

fn allowed_vertical_overlap(height: f32, other_height: f32, leading: f32) -> f32 {
    (leading * height.min(other_height)).max(0.5)
}

fn label_is_clear(
    rect: LayoutRect,
    index: usize,
    skipped_source: Option<usize>,
    sources: &[Vec<LayoutRect>],
    placed: &[BlockLayout],
    leading: f32,
) -> bool {
    label_rect_is_clear(
        rect,
        label_obstacles(index, skipped_source, sources, placed),
        leading,
    )
}

fn label_rect_is_clear(
    rect: LayoutRect,
    mut obstacles: impl Iterator<Item = LayoutRect>,
    leading: f32,
) -> bool {
    !obstacles.any(|obstacle| {
        if !rectangles_overlap(rect, obstacle) {
            return false;
        }
        let shared = (rect.1 + rect.3).min(obstacle.1 + obstacle.3) - rect.1.max(obstacle.1);
        shared > allowed_vertical_overlap(rect.3, obstacle.3, leading)
    })
}

fn rectangles_overlap(left: LayoutRect, right: LayoutRect) -> bool {
    left.0 < right.0 + right.2
        && left.0 + left.2 > right.0
        && left.1 < right.1 + right.3
        && left.1 + left.3 > right.1
}

// Saved rows may contain backend diagnostics. Only these known outcomes go
// into the display model, which resolves their strings in the current locale.
fn screen_block_failure_code(message: Option<&str>) -> &'static str {
    message
        .and_then(rust_protocol::screen_translation_failure_code)
        .filter(|code| {
            matches!(
                *code,
                "protected_values_changed" | "operation_deadline" | "empty_response"
            )
        })
        .unwrap_or_default()
}

pub(crate) fn apply_route_capabilities(
    window: &ScreenTranslationWindow,
    capabilities: Option<rust_protocol::TranslationBackendCapabilities>,
) {
    let flags = capabilities.unwrap_or_default();
    window.set_screen_route_capabilities(crate::ScreenRouteCapabilities {
        reported: capabilities.is_some(),
        structured_blocks: flags.structured_blocks,
        context_instructions: flags.context_instructions,
        glossary_guidance: flags.glossary_guidance,
    });
}

fn painted_label_bounds((x, y, width, height): LayoutRect, angle: f32) -> LayoutRect {
    if angle == 0.0 {
        return (x, y, width, height);
    }
    // Slint rotates the label about its top-left corner.
    let (sin, cos) = angle.to_radians().sin_cos();
    let (u, v) = (width * cos, -height * sin);
    let (s, t) = (width * sin, height * cos);
    (
        x + u.min(0.0) + v.min(0.0),
        y + s.min(0.0) + t.min(0.0),
        u.abs() + v.abs(),
        s.abs() + t.abs(),
    )
}

fn source_warning_occlusion(
    (x, y, width, height): LayoutRect,
    neighbours: impl Iterator<Item = LayoutRect> + Clone,
) -> ScreenWarningOcclusion {
    let stroke = 1.0_f32.min(width).min(height);
    if stroke <= 0.0 {
        return ScreenWarningOcclusion::default();
    }
    // Keep bounds plus one logical pixel free for raster edge coverage.
    let protected =
        neighbours.map(|(x, y, width, height)| (x - 1.0, y - 1.0, width + 2.0, height + 2.0));
    let top = (x, y, width, stroke);
    let bottom = (x, y + height - stroke, width, stroke);
    let left = (x, y, stroke, height);
    let right = (x + width - stroke, y, stroke, height);
    let blocked = |edge| {
        protected
            .clone()
            .any(|bounds| rectangles_overlap(edge, bounds))
    };
    let mut warning = ScreenWarningOcclusion {
        top: blocked(top),
        bottom: blocked(bottom),
        left: blocked(left),
        right: blocked(right),
        ..ScreenWarningOcclusion::default()
    };
    if warning.top && warning.bottom && warning.left && warning.right {
        let fallback = [(top, true), (bottom, true), (left, false), (right, false)]
            .into_iter()
            .filter_map(|(edge, horizontal)| {
                clear_warning_edge_segment(edge, horizontal, protected.clone())
            })
            .max_by(|a, b| a.2.max(a.3).total_cmp(&b.2.max(b.3)));
        if let Some((left, top, width, height)) = fallback {
            warning.fallback_x = left - x;
            warning.fallback_y = top - y;
            warning.fallback_width = width;
            warning.fallback_height = height;
        }
    }
    warning
}

fn selection_outline_occlusion(
    (x, y, width, height): LayoutRect,
    angle: f32,
    retained_source: impl Iterator<Item = LayoutRect> + Clone,
) -> ScreenWarningOcclusion {
    if angle == 0.0 {
        return source_warning_occlusion((x, y, width, height), retained_source);
    }

    // The label's stroke rotates with it. Protect conservative bounds in
    // that same coordinate system so these offsets apply to the drawn sides.
    let (sin, cos) = (-angle).to_radians().sin_cos();
    let in_label = retained_source.map(|(left, top, width, height)| {
        let (dx, dy) = (left - x, top - y);
        painted_label_bounds(
            (dx * cos - dy * sin, dx * sin + dy * cos, width, height),
            -angle,
        )
    });
    source_warning_occlusion((0.0, 0.0, width, height), in_label)
}

fn clear_warning_edge_segment(
    edge: LayoutRect,
    horizontal: bool,
    protected: impl Iterator<Item = LayoutRect>,
) -> Option<LayoutRect> {
    let (x, y, width, height) = edge;
    let (start, end) = if horizontal {
        (x, x + width)
    } else {
        (y, y + height)
    };
    let mut blocked: Vec<_> = protected
        .filter(|&bounds| rectangles_overlap(edge, bounds))
        .map(|(x, y, width, height)| {
            if horizontal {
                (x, x + width)
            } else {
                (y, y + height)
            }
        })
        .collect();
    blocked.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

    let mut cursor = start;
    let mut best = (start, 0.0);
    for (blocked_start, blocked_end) in blocked.into_iter().chain([(end, end)]) {
        let length = blocked_start - cursor;
        if length > best.1 {
            best = (cursor, length);
        }
        cursor = cursor.max(blocked_end);
    }

    (best.1 >= 1.0).then_some(if horizontal {
        (best.0, y, best.1, height)
    } else {
        (x, best.0, width, best.1)
    })
}

pub(crate) fn apply_snapshot(
    preview: &ScreenTranslationWindow,
    snapshot: &ScreenResultSnapshot,
    display_region: Option<PhysicalRect>,
) -> Result<Vec<BlockLayout>, String> {
    let measure_display = |region: PhysicalRect| {
        rust_platform_windows::screen_result_logical_work_area((
            region.x,
            region.y,
            region.width,
            region.height,
        ))
        .ok()
    };
    let capture_display = measure_display(snapshot.crop_rect).unwrap_or((1280.0, 720.0, 1.0));
    let result_display = display_region
        .and_then(measure_display)
        .unwrap_or(capture_display);
    apply_snapshot_for_display(preview, snapshot, capture_display, result_display)
}

fn apply_snapshot_for_display(
    preview: &ScreenTranslationWindow,
    snapshot: &ScreenResultSnapshot,
    capture_display: (f32, f32, f32),
    result_display: (f32, f32, f32),
) -> Result<Vec<BlockLayout>, String> {
    let (screen_width, screen_height, pixel_to_logical) = result_display;
    if result_display != capture_display && preview.get_screen_preserved_min_height() == 0.0 {
        let min_height =
            (preview.get_screen_content_height() + 38.0 + preview.get_screen_notice_height())
                .min(340.0);
        preview.set_screen_preserved_min_height(min_height);
    }
    let requested_mode = preview.get_screen_view_mode();
    apply_route_capabilities(preview, snapshot.route_capabilities);
    preview.set_screen_copy_ready_blocks(
        snapshot
            .blocks
            .iter()
            .filter(|block| block.copyable_translation().is_some())
            .count() as i32,
    );
    let translating = preview.get_screen_translating();
    preview.invoke_screen_keep_scroll_at_notice_change();
    preview.set_screen_source_retained(!translating && snapshot.all_source_text_retained());
    preview.set_screen_failed_blocks(if translating {
        0
    } else {
        snapshot
            .blocks
            .iter()
            .filter(|block| {
                block.completion != BlockCompletion::Completed || block.failure_message.is_some()
            })
            .count() as i32
    });
    let crop_size = CropPixelSize::from_screen_rect(snapshot.crop_rect);
    let inputs = snapshot
        .blocks
        .iter()
        .map(|block| BlockLayoutInput {
            quad: block.quad,
            fragment_quads: block.fragment_quads.clone(),
            block_id: block.block_id.clone(),
            source: block.source.clone(),
            translation: block.translation.clone(),
            bounds: CropLocalRect::from_ocr_bounds(block.bounds),
            fragments: block
                .fragments
                .iter()
                .copied()
                .map(CropLocalRect::from_ocr_bounds)
                .collect(),
            complete: block.completion == BlockCompletion::Completed
                && block.failure_message.is_none(),
            confidence_milli: block.confidence_milli,
        })
        .collect::<Vec<_>>();
    // Reserve room for the footer in the initial fit, regardless of its
    // current visibility, so translation status cannot change the image scale.
    let work_area = LogicalWorkArea {
        width: screen_width,
        height: screen_height - 52.0,
    };
    let projection = ResultViewMode::from_ui(requested_mode);
    let frame = snapshot.crop.as_deref();
    let mut cache = RenderCache::take(preview, snapshot.crop.as_ref());
    // A stored cache belongs to rows that were shown over this very capture.
    let crop_is_shown = cache.layout.is_some()
        && frame.is_some_and(|frame| {
            let shown = preview.get_screen_crop_image().size();
            (shown.width, shown.height) == (frame.rect.width, frame.rect.height)
        });
    if cache.repair.is_some() != preview.get_screen_use_repaired_image() {
        cache.repair = None;
        cache.layout = None;
    }
    let inputs = LayoutInputs {
        crop_size,
        blocks: inputs,
        projection,
        work_area,
        pixel_to_logical,
    };
    let mut new_repair = None;
    let layout = match cache.layout.take() {
        Some(layout) if layout.inputs == inputs => layout,
        _ => {
            let (layout, image) = render_layout(preview, inputs, frame, &mut cache);
            new_repair = image;
            layout
        }
    };
    let RenderedLayout {
        inputs: LayoutInputs { blocks: inputs, .. },
        plan,
        backgrounds,
    } = &layout;
    let scale = frame.map(|frame| image_scale(frame, plan));
    let layouts = &plan.blocks;
    let mut occupied = Vec::new();
    if layouts.iter().any(|row| row.not_placeable) {
        for (index, row) in layouts.iter().enumerate().filter(|(_, row)| row.placed) {
            if row.text_lines.is_empty() {
                let rect = (row.x, row.y, row.width, row.height);
                occupied.push((index, painted_label_bounds(rect, row.angle)));
            } else {
                occupied.extend(
                    row.text_lines
                        .iter()
                        .map(|&(rect, _)| (index, painted_label_bounds(rect, row.angle))),
                );
            }
        }
    }
    let retained_source = if projection == ResultViewMode::OnImage {
        layouts
            .iter()
            .zip(&plan.source_fragments)
            .enumerate()
            .filter(|(_, (row, _))| !row.placed || !row.replace_source || row.callout)
            .flat_map(|(index, (_, fragments))| {
                fragments.iter().copied().map(move |rect| (index, rect))
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let selection_occlusion = |index, rect, angle| {
        if retained_source.is_empty() {
            return ScreenWarningOcclusion::default();
        }
        let neighbours = retained_source
            .iter()
            .filter_map(|&(other, rect)| (other != index).then_some(rect));
        selection_outline_occlusion(rect, angle, neighbours)
    };
    let rows = layouts
        .iter()
        .zip(&snapshot.blocks)
        .zip(backgrounds)
        .enumerate()
        .map(|(index, ((block, document_block), &background))| {
            let ink = label_ink(block.source_ink, background);
            let incomplete = inputs
                .iter()
                .any(|input| input.block_id == block.block_id && !input.complete);
            let source_bounds = block.cut_source_line.unwrap_or(document_block.bounds);
            let (source_pixel_x, source_pixel_y, source_pixel_width, source_pixel_height) =
                source_preview_pixels(frame, source_bounds);
            let not_placeable = block.not_placeable && !(translating && incomplete);
            let warning_occlusion = if not_placeable {
                let rect = match (block.cut_source_line, scale) {
                    (Some(_), Some((sx, sy))) => (
                        source_pixel_x as f32 * sx,
                        source_pixel_y as f32 * sy,
                        // Match the link clearance in ScreenImageResult.cut-width.
                        (source_pixel_width as f32 * sx - 3.0).max(1.0),
                        source_pixel_height as f32 * sy,
                    ),
                    _ => (
                        block.source_x,
                        block.source_y,
                        block.source_width,
                        block.source_height,
                    ),
                };
                let neighbours = occupied
                    .iter()
                    .filter_map(|&(other, rect)| (other != index).then_some(rect));
                source_warning_occlusion(rect, neighbours)
            } else {
                ScreenWarningOcclusion::default()
            };
            ScreenBlockOverlay {
                block_id: block.block_id.as_str().into(),
                logical_index: 0,
                secondary_line: false,
                source: block.source.clone().into(),
                translation: block.display_translation.clone().into(),
                failed: !translating && incomplete,
                failure_code: screen_block_failure_code(document_block.failure_message.as_deref())
                    .into(),
                copy_ready: document_block.copyable_translation().is_some(),
                x: block.x,
                y: block.y,
                width: block.width,
                height: block.height,
                source_x: block.source_x,
                source_y: block.source_y,
                source_width: block.source_width,
                source_height: block.source_height,
                low_confidence: block.low_confidence,
                ocr_readings_disagree: document_block.ocr_readings_disagree,
                source_may_be_cut: block.cut_source_line.is_some(),
                source_pixel_x,
                source_pixel_y,
                source_pixel_width,
                source_pixel_height,
                replace_source: block.replace_source,
                placed: block.placed,
                dual_pair: block.dual_pair,
                callout: block.callout,
                not_placeable,
                warning_occlusion,
                selection_occlusion: if block.placed && block.text_lines.is_empty() {
                    selection_occlusion(
                        index,
                        (block.x, block.y, block.width, block.height),
                        block.angle,
                    )
                } else {
                    ScreenWarningOcclusion::default()
                },
                editable_source: block.editable_source,
                overflow: block.overflow,
                reflowed: block.reflowed,
                font_size: block.font_size,
                angle: block.angle,
                font_weight: if block.bold {
                    BOLD_WEIGHT
                } else {
                    REGULAR_WEIGHT
                },
                // Shown behind DUAL's two lines, which take more room than
                // the source and must stay readable over what they cover.
                plate: slint_color(background.unwrap_or(DEFAULT_PLATE)),
                ink: slint_color(ink),
                shadow: shadow_for(
                    ink,
                    background,
                    block.callout || projection == ResultViewMode::Dual,
                ),
            }
        })
        .collect::<Vec<_>>();
    let can_save_translated = frame.is_some()
        && if projection == ResultViewMode::OnImage {
            rows.iter().any(has_exported_translation)
        } else {
            inputs.iter().any(|block| {
                block.complete
                    && translation_needs_visual_replacement(&block.source, &block.translation)
            })
        };
    let connectors = plan
        .connectors
        .iter()
        .filter_map(|connector| {
            Some(ScreenConnectorOverlay {
                block_id: connector.block_id.as_str().into(),
                start_x: connector.start_x,
                start_y: connector.start_y,
                end_x: connector.end_x,
                end_y: connector.end_y,
                ink: rows
                    .iter()
                    .find(|row| row.block_id.as_str() == connector.block_id.as_str())?
                    .ink,
            })
        })
        .collect::<Vec<_>>();
    preview.set_screen_can_save_translated(can_save_translated);
    let mut paint_blocks = Vec::new();
    if layouts.iter().any(|row| !row.text_lines.is_empty()) {
        for (index, (logical, layout)) in rows.iter().zip(layouts).enumerate() {
            let mut paint = logical.clone();
            paint.logical_index = index as i32;
            if layout.text_lines.is_empty() {
                paint_blocks.push(paint);
            } else {
                for (line, &((x, y, width, height), ref text)) in
                    layout.text_lines.iter().enumerate()
                {
                    (paint.x, paint.y, paint.width, paint.height) = (x, y, width, height);
                    paint.selection_occlusion =
                        selection_occlusion(index, (x, y, width, height), paint.angle);
                    paint.translation = text.as_str().into();
                    paint.secondary_line = line > 0;
                    paint_blocks.push(paint.clone());
                }
            }
        }
    }
    preview.set_screen_paint_blocks(ModelRc::new(VecModel::from(paint_blocks)));
    preview.set_screen_has_overflow_pairs(rows.iter().any(|row| row.dual_pair));
    preview.set_screen_connectors(ModelRc::new(VecModel::from(connectors)));
    preview.set_screen_image_content_width(plan.image_width);
    preview.set_screen_image_content_height(plan.image_height);
    preview.set_screen_total_content_height(plan.content_height as f32);
    // After a monitor change, reflow the canvas inside the user's current window.
    if preview.get_screen_preserved_min_height() == 0.0 {
        preview.set_screen_content_width(plan.content_width as f32);
        preview.set_screen_content_height(plan.viewport_height as f32);
    }
    preview.set_screen_image_expired(snapshot.crop.is_none());
    preview.set_screen_view_mode(visible_ui_mode(requested_mode, snapshot.crop.is_some()));
    if snapshot.crop.is_none()
        || usize::try_from(preview.get_screen_selected_block())
            .is_ok_and(|index| index >= snapshot.blocks.len())
    {
        preview.set_screen_selected_block(-1);
        preview.set_screen_editor_visible(false);
    }
    if !crop_is_shown {
        preview.set_screen_crop_image(match frame {
            Some(frame) => frame_image(frame)?,
            None => Image::default(),
        });
    }
    preview.set_screen_capture_reported_protection(
        snapshot
            .crop
            .as_deref()
            .is_some_and(RgbaFrame::display_reported_protected_content),
    );
    preview.set_screen_use_repaired_image(cache.repair.is_some());
    if new_repair.is_some() || cache.repair.is_none() {
        preview.set_screen_repaired_image(new_repair.unwrap_or_default());
    }
    let layouts = layouts.to_vec();
    cache.layout = Some(layout);
    preview.set_screen_blocks(ModelRc::new(SnapshotRows {
        rows: VecModel::from(rows),
        cache: RefCell::new(cache),
    }));
    Ok(layouts)
}

/// Plans the labels and rebuilds the picture under them. The image is `None`
/// when the window already shows the right one, or when nothing is replaced;
/// `cache.repair` tells which.
fn render_layout(
    window: &ScreenTranslationWindow,
    inputs: LayoutInputs,
    frame: Option<&RgbaFrame>,
    cache: &mut RenderCache,
) -> (RenderedLayout, Option<Image>) {
    cache.measured.start_layout();
    let mut plan = plan_screen_result_layout_for_display(
        inputs.crop_size,
        &inputs.blocks,
        inputs.projection,
        inputs.work_area,
        &SlintScreenTextMeasurer {
            window,
            measured: &cache.measured,
        },
        frame,
        inputs.pixel_to_logical,
    );
    let scale = frame.map(|frame| image_scale(frame, &plan));
    let shown_repair = cache.repair.take();
    let mut image = None;
    if let Some((frame, scale)) = frame.zip(scale).filter(|_| {
        !plan.masks.is_empty()
            || !plan.oriented_masks.is_empty()
            || !plan.plain_text_masks.is_empty()
    }) {
        let repair_inputs = RepairInputs::new(frame, &plan, scale);
        let repair = shown_repair
            .filter(|shown| shown.inputs == repair_inputs)
            .unwrap_or_else(|| {
                let (repaired, failed_quads) = repair_inputs.repaired_image(frame);
                image = Some(repaired);
                Repair {
                    inputs: repair_inputs,
                    failed_quads,
                }
            });
        // If the picture offers no safe background sample, retain its
        // pixels and use the existing opaque label instead of guessing.
        for block in &mut plan.blocks {
            if inputs.blocks.iter().any(|input| {
                input.block_id == block.block_id
                    && (input
                        .fragment_quads
                        .iter()
                        .any(|quad| repair.failed_quads.contains(quad))
                        || input
                            .quad
                            .is_some_and(|quad| repair.failed_quads.contains(&quad)))
            }) {
                block.callout = true;
            }
        }
        cache.repair = Some(repair);
    }
    let backgrounds = plan
        .blocks
        .iter()
        .map(|block| {
            block.source_background.or_else(|| {
                frame.zip(scale).and_then(|(frame, scale)| {
                    surrounding_color(frame, (block.x, block.y, block.width, block.height), scale)
                })
            })
        })
        .collect();
    let layout = RenderedLayout {
        inputs,
        plan,
        backgrounds,
    };
    (layout, image)
}

fn image_scale(frame: &RgbaFrame, plan: &ScreenResultLayoutPlan) -> (f32, f32) {
    (
        plan.image_width / frame.rect.width.max(1) as f32,
        plan.image_height / frame.rect.height.max(1) as f32,
    )
}

pub(crate) fn has_exported_translation(row: &ScreenBlockOverlay) -> bool {
    row.placed
        && (row.replace_source || row.callout)
        && row.copy_ready
        && !row.translation.trim().is_empty()
}

/// The areas of the capture that [`RepairInputs::repaired_image`] rebuilds and
/// respects, in capture pixels.
#[derive(PartialEq)]
struct RepairInputs {
    regions: Vec<PixelRect>,
    protected: Vec<PixelRect>,
    sampling_exclusions: Vec<PixelRect>,
    owned_overlap: Vec<PixelRect>,
    oriented_masks: Vec<PhysicalQuad>,
    protected_quads: Vec<PhysicalQuad>,
    plain_text_masks: Vec<(PixelRect, [u8; 3])>,
}

#[cfg(test)]
fn repaired_image(
    frame: &RgbaFrame,
    plan: &ScreenResultLayoutPlan,
    scale: (f32, f32),
) -> (Image, Vec<PhysicalQuad>) {
    RepairInputs::new(frame, plan, scale).repaired_image(frame)
}

impl RepairInputs {
    fn new(frame: &RgbaFrame, plan: &ScreenResultLayoutPlan, scale: (f32, f32)) -> Self {
        let to_pixels = |(x, y, width, height): LayoutRect| PixelRect {
            left: (x / scale.0).floor() as i64,
            top: (y / scale.1).floor() as i64,
            right: ((x + width) / scale.0).ceil() as i64,
            bottom: ((y + height) / scale.1).ceil() as i64,
        };
        let regions = plan
            .masks
            .iter()
            .map(|mask| {
                let mut region = to_pixels((mask.x, mask.y, mask.width, mask.height))
                    .inflate(MASK_MARGIN, MASK_MARGIN);
                if let Some(&left) = plan.mask_left_limits.get(&mask.block_id) {
                    region.left = region.left.max(left);
                }
                region
            })
            .collect::<Vec<_>>();
        let mut protected = Vec::new();
        let mut sampling_exclusions = Vec::new();
        let mut owned_overlap = Vec::new();
        let replaced_lines = plan
            .blocks
            .iter()
            .zip(&plan.source_fragments)
            .filter(|(block, _)| block.placed && block.replace_source && block.angle == 0.0)
            .flat_map(|(block, fragments)| {
                fragments
                    .iter()
                    .copied()
                    .enumerate()
                    .map(move |(index, fragment)| {
                        (
                            fragment,
                            index + 1 == fragments.len() && block.source.trim_end().ends_with('.'),
                            fragments.len() == 1 && !block.overflow,
                            block.placed_in_margin && index + 1 == fragments.len(),
                        )
                    })
            })
            .map(|(fragment, ends_with_period, single_line, margin_tail)| {
                (
                    to_pixels(fragment),
                    ends_with_period,
                    single_line,
                    margin_tail,
                )
            })
            .collect::<Vec<_>>();
        for (index, block) in plan.blocks.iter().enumerate() {
            if block.replace_source
                || plan
                    .masks
                    .iter()
                    .any(|mask| mask.block_id == block.block_id)
            {
                continue;
            }
            let horizontal = block
                .source_quad
                .and_then(OrientedBox::new)
                .is_none_or(|oriented| oriented.angle.abs() < 2.0);
            for kept in plan.source_fragments[index].iter().copied().map(to_pixels) {
                if horizontal {
                    for &(replaced, ends_with_period, single_line, margin_tail) in &replaced_lines {
                        let ink = if replaced.top < kept.top {
                            upper_ink_inside_lower_padding(frame, replaced, kept, ends_with_period)
                                .or_else(|| {
                                    if margin_tail {
                                        anchored_overlap_ink(
                                            frame,
                                            replaced,
                                            kept,
                                            InkAnchor::Above,
                                        )
                                    } else {
                                        None
                                    }
                                })
                        } else if single_line {
                            lower_ink_inside_upper_padding(frame, kept, replaced)
                        } else {
                            None
                        };
                        if let Some(ink) = ink {
                            owned_overlap.extend(ink);
                        }
                    }
                }
                protected.push(kept);
            }
            sampling_exclusions.push(to_pixels((
                block.source_x,
                block.source_y,
                block.source_width,
                block.source_height,
            )));
        }
        let protected_quads = plan
            .blocks
            .iter()
            .filter(|block| !block.replace_source)
            .map(|block| {
                if let Some(quad) = block.source_quad {
                    return quad;
                }
                let r = to_pixels((
                    block.source_x,
                    block.source_y,
                    block.source_width,
                    block.source_height,
                ));
                PhysicalQuad {
                    points: [
                        (r.left, r.top),
                        (r.right, r.top),
                        (r.right, r.bottom),
                        (r.left, r.bottom),
                    ]
                    .map(|(x, y)| rust_protocol::PhysicalPoint {
                        x: x as i32,
                        y: y as i32,
                    }),
                }
            })
            .collect::<Vec<_>>();
        Self {
            regions,
            protected,
            sampling_exclusions,
            owned_overlap,
            oriented_masks: plan.oriented_masks.clone(),
            protected_quads,
            plain_text_masks: plan.plain_text_masks.clone(),
        }
    }

    /// The capture with the replaced text rebuilt from its background: under the
    /// source glyphs, with a margin for their anti-aliased edges, except where
    /// text that stays unchanged is drawn. A wider translation is drawn over the
    /// untouched picture beside it.
    fn repaired_image(&self, frame: &RgbaFrame) -> (Image, Vec<PhysicalQuad>) {
        let (mut pixels, _) = repaired_pixels_with_owned_overlap(
            frame,
            &self.regions,
            &self.protected,
            &self.sampling_exclusions,
            &self.owned_overlap,
        );
        let failed = repair_oriented(
            frame,
            &mut pixels,
            &self.oriented_masks,
            &self.protected_quads,
        );
        let stride = frame.rect.width as usize * 4;
        for &(rect, [red, green, blue]) in &self.plain_text_masks {
            for y in rect.top as usize..rect.bottom as usize {
                let from = y * stride + rect.left as usize * 4;
                let to = y * stride + rect.right as usize * 4;
                for pixel in pixels[from..to].chunks_exact_mut(4) {
                    pixel.copy_from_slice(&[red, green, blue, 255]);
                }
            }
        }
        (
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &pixels,
                frame.rect.width,
                frame.rect.height,
            )),
            failed,
        )
    }
}

/// The design's plate, kept where the picture offers no colour: a callout
/// placed below the image, or a result whose pixels have expired.
const DEFAULT_PLATE: [u8; 3] = [0x12, 0x0e, 0x09];
/// Pixels added around a rebuilt text area for the anti-aliased fringe of
/// glyphs the OCR box stops at. Detection boxes already keep a margin; a
/// wider one would eat the background between close rows.
const MASK_MARGIN: i64 = 2;
const DARK_INK: [u8; 3] = [0x14, 0x14, 0x14];
const LIGHT_INK: [u8; 3] = [0xf3, 0xe9, 0xcf];
// Image labels can render at small sizes. Use the same WCAG 2.2 contrast
// target for all of them against the estimated background.
const MIN_INK_CONTRAST: f32 = 4.5;

/// The colour around `rect` (layout coordinates) in the captured picture: the
/// median of a two-pixel ring just outside it. A fixed dark plate looked like
/// a sticker on a game interface and like a black box on a light page.
fn surrounding_color(
    frame: &rust_platform_windows::screen_capture::RgbaFrame,
    rect: LayoutRect,
    scale: (f32, f32),
) -> Option<[u8; 3]> {
    let width = i64::from(frame.rect.width);
    let height = i64::from(frame.rect.height);
    let to_pixel = |value: f32, factor: f32| (value / factor.max(f32::EPSILON)).floor() as i64;
    let left = to_pixel(rect.0, scale.0);
    let top = to_pixel(rect.1, scale.1);
    let right = to_pixel(rect.0 + rect.2, scale.0);
    let bottom = to_pixel(rect.1 + rect.3, scale.1);
    let mut channels: [Vec<u8>; 3] = Default::default();
    let mut take = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= width || y >= height {
            return;
        }
        if let Some([red, green, blue, _]) = frame.pixel(x as u32, y as u32) {
            channels[0].push(red);
            channels[1].push(green);
            channels[2].push(blue);
        }
    };
    for offset in 1..=2 {
        for x in (left - offset)..=(right + offset) {
            take(x, top - offset);
            take(x, bottom + offset);
        }
        for y in (top - offset)..=(bottom + offset) {
            take(left - offset, y);
            take(right + offset, y);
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

fn relative_luminance(color: [u8; 3]) -> f32 {
    let [red, green, blue] = color.map(|value| {
        let srgb = f32::from(value) / 255.0;
        if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * red + 0.7152 * green + 0.0722 * blue
}

fn contrast_ratio(ink_luminance: f32, background_luminance: f32) -> f32 {
    (ink_luminance.max(background_luminance) + 0.05)
        / (ink_luminance.min(background_luminance) + 0.05)
}

/// Keep the design's dark or cream ink when it meets the contrast target.
fn ink_for(plate: [u8; 3]) -> [u8; 3] {
    let background = relative_luminance(plate);
    let dark = contrast_ratio(relative_luminance(DARK_INK), background);
    let light = contrast_ratio(relative_luminance(LIGHT_INK), background);
    if dark >= light && dark >= MIN_INK_CONTRAST {
        DARK_INK
    } else if light >= MIN_INK_CONTRAST {
        LIGHT_INK
    } else if contrast_ratio(0.0, background) >= contrast_ratio(1.0, background) {
        [0; 3]
    } else {
        [255; 3]
    }
}

/// Preserve the source colour when possible and adjust it only as far as
/// necessary toward black or white to reach the contrast target.
fn label_ink(source_ink: Option<[u8; 3]>, background: Option<[u8; 3]>) -> [u8; 3] {
    let background = background.unwrap_or(DEFAULT_PLATE);
    let Some(ink) = source_ink else {
        return ink_for(background);
    };
    let plate_luminance = relative_luminance(background);
    let ink_luminance = relative_luminance(ink);
    if contrast_ratio(ink_luminance, plate_luminance) >= MIN_INK_CONTRAST {
        return ink;
    }

    let (endpoint, endpoint_luminance) = if ink_luminance <= plate_luminance {
        (0_u16, 0.0)
    } else {
        (255, 1.0)
    };
    if contrast_ratio(endpoint_luminance, plate_luminance) < MIN_INK_CONTRAST {
        return ink_for(background);
    }
    let mix = |amount: u16| {
        ink.map(|channel| {
            let mixed = u16::from(channel) * (255 - amount) + endpoint * amount;
            ((mixed + 127) / 255) as u8
        })
    };
    // All channels move in the same direction. Integer interpolation
    // keeps the search monotonic for the colours actually painted.
    let (mut low, mut high) = (0, 255);
    while high - low > 1 {
        let amount = low + (high - low) / 2;
        if contrast_ratio(relative_luminance(mix(amount)), plate_luminance) >= MIN_INK_CONTRAST {
            high = amount;
        } else {
            low = amount;
        }
    }
    mix(high)
}

/// A shadow helps bright ink on a dark image. A light surface or an opaque
/// plate already provides contrast, and a shifted copy doubles grey text.
fn shadow_for(ink: [u8; 3], background: Option<[u8; 3]>, plated: bool) -> slint::Color {
    if !plated
        && background
            .is_some_and(|background| relative_luminance(ink) > relative_luminance(background))
    {
        slint::Color::from_argb_u8(140, 0, 0, 0)
    } else {
        slint::Color::from_argb_u8(0, 0, 0, 0)
    }
}

fn slint_color([red, green, blue]: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(red, green, blue)
}

pub(crate) fn editor_position(
    window: &ScreenTranslationWindow,
    block_index: usize,
) -> Option<(f32, f32)> {
    let block = window.get_screen_blocks().row_data(block_index)?;
    let visible_width = window.get_screen_visible_width().max(1.0);
    let visible_height = window.get_screen_visible_height().max(1.0);
    let editor_width = 330.0_f32.min((visible_width - 16.0).max(1.0));
    let editor_height = 282.0_f32.min((visible_height - 16.0).max(1.0));
    let source_x = block.x - window.get_screen_scroll_x();
    let right_candidate = source_x + block.width + 8.0;
    let left_candidate = source_x - editor_width - 8.0;
    let x = if right_candidate + editor_width <= visible_width {
        right_candidate
    } else {
        left_candidate
    }
    .clamp(8.0, (visible_width - editor_width - 8.0).max(8.0));
    let y = (block.y - window.get_screen_scroll_offset())
        .clamp(8.0, (visible_height - editor_height - 8.0).max(8.0));
    Some((x, y))
}

fn fitted_image_size(
    crop: CropPixelSize,
    work_area: LogicalWorkArea,
    pixel_to_logical: f32,
) -> (f32, f32) {
    if crop.width == 0 || crop.height == 0 {
        return (320.0, 200.0);
    }
    let native_scale = MAX_IMAGE_SCALE * pixel_to_logical;
    let scale = native_scale
        .min((work_area.width - 32.0).max(1.0) / crop.width as f32)
        .min((work_area.height - 70.0).max(1.0) / crop.height as f32)
        .max(0.01);
    let width = crop.width as f32 * scale;
    let height = crop.height as f32 * scale;
    if scale == native_scale {
        // A whole physical pixel can cover a fraction of a logical pixel.
        // Round the containing viewport, but keep the bitmap and overlays exact.
        (width, height)
    } else {
        (width.round().max(1.0), height.round().max(1.0))
    }
}

fn source_preview_pixels(frame: Option<&RgbaFrame>, source: PhysicalRect) -> (i32, i32, i32, i32) {
    let Some(frame) = frame else {
        return (0, 0, 0, 0);
    };
    let clip = |start: i32, length: u32, limit: u32| {
        let limit = i64::from(limit.min(i32::MAX as u32));
        let start = i64::from(start);
        let left = start.clamp(0, limit);
        let right = (start + i64::from(length)).clamp(left, limit);
        (left as i32, (right - left) as i32)
    };
    let (x, width) = clip(source.x, source.width, frame.rect.width);
    let (y, height) = clip(source.y, source.height, frame.rect.height);
    (x, y, width, height)
}

fn frame_image(frame: &RgbaFrame) -> Result<Image, String> {
    let row_bytes = frame
        .rect
        .width
        .checked_mul(4)
        .ok_or_else(|| "screen crop row is too wide".to_owned())? as usize;
    let packed = if frame.stride as usize == row_bytes {
        Cow::Borrowed(frame.pixels.as_slice())
    } else {
        let mut packed = Vec::with_capacity(row_bytes.saturating_mul(frame.rect.height as usize));
        for row in frame.pixels.chunks_exact(frame.stride as usize) {
            packed.extend_from_slice(
                row.get(..row_bytes)
                    .ok_or_else(|| "screen crop stride is too small".to_owned())?,
            );
        }
        Cow::Owned(packed)
    };
    if packed.len() != row_bytes.saturating_mul(frame.rect.height as usize) {
        return Err("screen crop pixel buffer is incomplete".to_owned());
    }
    Ok(Image::from_rgba8(
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &packed,
            frame.rect.width,
            frame.rect.height,
        ),
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::{PhysicalRect, ScreenBlockId};

    use super::{
        BlockLayoutInput, CropLocalRect, CropPixelSize, LogicalTextSize, LogicalWorkArea,
        MIN_FONT_SIZE, ResultViewMode, ScreenResultWindowMode, ScreenTextMeasurer,
        fitted_image_size, layout_blocks, plan_screen_result_layout,
        plan_screen_result_layout_with_frame, preserve_editor_on_snapshot_refresh,
        translation_needs_visual_replacement, visible_mode, visible_ui_mode,
    };

    #[test]
    fn grey_date_darkens_for_contrast_without_an_offset_shadow() {
        let ink = [150, 153, 160];
        let page = [248, 249, 251];
        let adjusted = super::label_ink(Some(ink), Some(page));
        assert!(adjusted[0] < ink[0]);
        assert!(adjusted[0] > super::DARK_INK[0] && adjusted[0] < adjusted[2]);
        assert!(
            super::contrast_ratio(
                super::relative_luminance(adjusted),
                super::relative_luminance(page),
            ) >= super::MIN_INK_CONTRAST
        );
        assert_eq!(super::shadow_for(adjusted, Some(page), false).alpha(), 0);
        assert!(super::shadow_for([240; 3], Some([22; 3]), false).alpha() > 0);
        assert_eq!(super::shadow_for([240; 3], Some([22; 3]), true).alpha(), 0);
    }

    #[test]
    fn solid_label_backgrounds_get_readable_ink() {
        for plate in (0..=255)
            .map(|shade| [shade; 3])
            .chain([[220, 0, 90], [0, 142, 193]])
        {
            let ink = super::ink_for(plate);
            assert!(
                super::contrast_ratio(
                    super::relative_luminance(ink),
                    super::relative_luminance(plate),
                ) >= super::MIN_INK_CONTRAST,
                "{plate:?}, {ink:?}"
            );
        }
        assert_eq!(
            super::label_ink(Some([0, 80, 175]), Some([250; 3])),
            [0, 80, 175]
        );
        let dark_plate = [70; 3];
        let adjusted = super::label_ink(Some([140, 150, 160]), Some(dark_plate));
        assert!(adjusted[0] > 140 && adjusted[0] < adjusted[2]);
        assert!(
            super::contrast_ratio(
                super::relative_luminance(adjusted),
                super::relative_luminance(dark_plate),
            ) >= super::MIN_INK_CONTRAST
        );
        // White cannot reach the target on this plate, while dark ink can.
        assert_eq!(
            super::label_ink(Some([255; 3]), Some([132; 3])),
            super::DARK_INK
        );
    }

    struct FakeMeasurer {
        height_multiplier: f32,
    }

    impl ScreenTextMeasurer for FakeMeasurer {
        fn measure(&self, text: &str, width: f32, font_size: f32, _bold: bool) -> LogicalTextSize {
            let glyph_width = font_size * 0.56;
            let lines = ((text.chars().count() as f32 * glyph_width) / width.max(1.0))
                .ceil()
                .max(1.0);
            LogicalTextSize {
                width: width.min(text.chars().count() as f32 * glyph_width),
                height: lines * font_size * 1.35 * self.height_multiplier,
            }
        }
    }

    fn normal_measurer() -> FakeMeasurer {
        FakeMeasurer {
            height_multiplier: 1.0,
        }
    }

    fn dense_document_example() -> (Vec<BlockLayoutInput>, RgbaFrame) {
        let blocks = (0..12)
            .map(|index| BlockLayoutInput {
                block_id: ScreenBlockId::from(format!("paragraph-{index}").as_str()),
                source: "Paragraph".into(),
                translation: "Абзац с переводом".into(),
                bounds: CropLocalRect {
                    x: 25,
                    y: 25 + index * 21,
                    width: 110,
                    height: 18,
                },
                fragments: Vec::new(),
                quad: None,
                fragment_quads: Vec::new(),
                complete: true,
                confidence_milli: 990,
            })
            .collect();
        let rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 900,
            height: 680,
        };
        let frame = RgbaFrame::try_new(
            rect,
            rect.width * 4,
            vec![255; (rect.width * rect.height * 4) as usize],
        )
        .unwrap();
        (blocks, frame)
    }

    #[test]
    fn dual_keeps_a_native_scale_document_inside_the_viewport_limit() {
        let (mut blocks, frame) = dense_document_example();
        blocks[0].translation = "Длинный абзац с несколькими предложениями. ".repeat(18);
        let work_area = LogicalWorkArea {
            width: 1280.0,
            height: 700.0,
        };
        let plan = plan_screen_result_layout_with_frame(
            CropPixelSize {
                width: 900,
                height: 680,
            },
            &blocks,
            ResultViewMode::Dual,
            work_area,
            &normal_measurer(),
            Some(&frame),
        );
        assert_eq!(plan.image_height, 680.0, "keep native image scale");
        assert!(
            plan.blocks.iter().any(|row| row.dual_pair),
            "exercise DUAL pairs"
        );
        assert_eq!(
            plan.viewport_height, 630,
            "the image can scroll below the viewport"
        );
    }

    #[test]
    fn document_reflow_keeps_protected_artwork_inside_the_source_bounds() {
        let (mut blocks, mut frame) = dense_document_example();
        // An antialiased edge can lie just inside the OCR rectangle. The
        // ordinary placer already separated this edge from the word.
        let protected_pixel = (frame.stride * 28 + 26 * 4) as usize;
        frame.pixels[protected_pixel..protected_pixel + 4].copy_from_slice(&[162, 183, 199, 255]);
        blocks[0].translation = "Абзац с итоговым переводом".into();
        let measurer = normal_measurer();
        let mut plan = plan_screen_result_layout_with_frame(
            CropPixelSize {
                width: 900,
                height: 680,
            },
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 1280.0,
                height: 800.0,
            },
            &measurer,
            Some(&frame),
        );
        plan.blocks[0].overflow = true;
        let first = blocks[0].block_id.clone();
        plan.mask_left_limits.insert(first.clone(), 32);

        super::reflow_plain_text_columns(
            &mut plan,
            &blocks,
            &vec![false; blocks.len()],
            &frame,
            (1.0, 1.0),
            &measurer,
        );
        assert_eq!(plan.mask_left_limits[&first], 32);
        assert!(plan.plain_text_masks.is_empty());
        assert!(!plan.blocks[0].reflowed);

        plan.mask_left_limits.remove(&first);
        super::reflow_plain_text_columns(
            &mut plan,
            &blocks,
            &vec![false; blocks.len()],
            &frame,
            (1.0, 1.0),
            &measurer,
        );
        assert!(plan.blocks.iter().all(|row| row.reflowed));
    }

    #[test]
    fn a_proven_gap_clears_old_ink_without_erasing_the_next_line() {
        let blocks = [
            BlockLayoutInput {
                block_id: ScreenBlockId::from("above"),
                source: "Color".into(),
                translation: "Цвет".into(),
                bounds: CropLocalRect {
                    x: 20,
                    y: 11,
                    width: 66,
                    height: 21,
                },
                quad: None,
                fragments: vec![],
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 955,
            },
            BlockLayoutInput {
                block_id: ScreenBlockId::from("below"),
                source: "Packing included".into(),
                translation: String::new(),
                bounds: CropLocalRect {
                    x: 20,
                    y: 25,
                    width: 92,
                    height: 20,
                },
                quad: None,
                fragments: vec![],
                fragment_quads: vec![],
                complete: false,
                confidence_milli: 955,
            },
        ];
        let source = |bridge: bool| {
            let pixels = (0..56)
                .flat_map(|y| {
                    (0..144).flat_map(move |x| {
                        let stem = [24, 34, 44, 54, 64]
                            .iter()
                            .any(|&left| (left..left + 2).contains(&x));
                        let ink = (stem && ((16..27).contains(&y) || (31..41).contains(&y)))
                            || (bridge && x == 24 && (26..32).contains(&y));
                        let color = if ink { [40; 3] } else { [255; 3] };
                        [color[0], color[1], color[2], 255]
                    })
                })
                .collect();
            RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 144,
                    height: 56,
                },
                144 * 4,
                pixels,
            )
            .unwrap()
        };
        let frame = source(false);
        let plan = plan_screen_result_layout_with_frame(
            CropPixelSize {
                width: 144,
                height: 56,
            },
            &blocks,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 600.0,
                height: 400.0,
            },
            &normal_measurer(),
            Some(&frame),
        );
        assert!(plan.blocks[0].placed);
        let (repaired, _) = super::repaired_image(&frame, &plan, (1.0, 1.0));
        let rgba = repaired.to_rgba8().unwrap();
        let pixel = |x, y| rgba.as_slice()[(y * 144 + x) as usize];
        assert!(
            pixel(24, 26).r >= 245,
            "remove old ink within the padded next box"
        );
        assert_eq!(pixel(24, 31).r, 40, "preserve the next line");
        let bridged = source(true);
        let boxes = super::source_line_boxes(&blocks, Some(&bridged));
        assert_eq!(
            boxes[1][0].top, 25,
            "no witnessed gap when the ink connects"
        );

        use rust_protocol::{PhysicalPoint, PhysicalQuad};
        let quad = |points: [(i32, i32); 4]| PhysicalQuad {
            points: points.map(|(x, y)| PhysicalPoint { x, y }),
        };
        let first = blocks[1].bounds;
        let tail = local_rect(20, 35, 60, 14);
        let mixed = [
            blocks[0].clone(),
            BlockLayoutInput {
                bounds: local_rect(20, 25, 92, 24),
                quad: Some(quad([(20, 25), (112, 25), (112, 49), (20, 49)])),
                fragments: vec![first, tail],
                fragment_quads: vec![
                    quad([(20, 25), (112, 25), (112, 45), (20, 45)]),
                    quad([(20, 35), (80, 38), (80, 49), (20, 46)]),
                ],
                ..blocks[1].clone()
            },
        ];
        let boxes = super::source_line_boxes(&mixed, Some(&frame));
        assert_eq!(boxes[0][0].bottom, 28);
        assert_eq!(boxes[1][0].top, 28, "split the horizontal first line");
        assert_eq!(
            boxes[1][1],
            super::pixel_rect(tail),
            "preserve the tilted tail"
        );

        let tilted = quad([(20, 25), (112, 29), (112, 45), (20, 41)]);
        let tilted_block = [
            blocks[0].clone(),
            BlockLayoutInput {
                quad: Some(tilted),
                fragment_quads: vec![tilted],
                ..blocks[1].clone()
            },
        ];
        let boxes = super::source_line_boxes(&tilted_block, Some(&frame));
        assert_eq!(boxes[0][0].bottom, 32);
        assert_eq!(boxes[1][0].top, 25, "preserve a rotated block");
    }

    #[test]
    fn single_line_clearance_ignores_strokes_from_adjacent_rows() {
        use crate::screen_inpaint::{PixelRect, glyph_metrics, single_line_glyph_metrics};

        let pixels = (0..48)
            .flat_map(|y| {
                (0..160).flat_map(move |x| {
                    let glyph = [21, 33, 44, 57, 71, 82]
                        .iter()
                        .any(|&start| (start..start + 3).contains(&x));
                    let line = (22..31).contains(&y) && glyph;
                    let other_row = ((14..17).contains(&y) || (35..38).contains(&y))
                        && (glyph || (99..103).contains(&x));
                    let ink = if line || other_row { 32 } else { 255 };
                    [ink, ink, ink, 255]
                })
            })
            .collect();
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 160,
                height: 48,
            },
            160 * 4,
            pixels,
        )
        .unwrap();
        let rect = PixelRect {
            left: 18,
            top: 13,
            right: 91,
            bottom: 38,
        };
        assert!(glyph_metrics(&frame, rect, (0, 160)).unwrap().continues.1);
        let line = single_line_glyph_metrics(&frame, rect, (0, 160)).unwrap();
        assert_eq!(line.core, (22, 31));
        assert!(!line.continues.1);
        assert_eq!(line.free_right, 160);
    }

    #[test]
    fn a_padded_lower_row_can_be_cleared_within_the_original_line() {
        let placement = super::Placement {
            x: 34.0,
            top: 58.0,
            band_top: 62.0,
            band_height: 12.0,
            baseline: Some(74.0),
            right: 242.0,
            growth_right: 242.0,
            bottom: 72.4,
            source_height: 20.0,
            stacked: false,
        };
        let place = |accepts: fn(super::LayoutRect) -> bool| {
            super::single_line(
                "Особенности:",
                &placement,
                (380.0, 220.0),
                12.0,
                false,
                &normal_measurer(),
                &accepts,
            )
        };
        let shifted = place(|_| true).unwrap();
        assert!((58.0..59.2).contains(&shifted.1));
        assert!(place(|rect| rect.1 >= 59.2).is_none());
    }

    #[test]
    fn a_dense_line_uses_the_exact_gap_without_covering_either_neighbour() {
        let block = |id: &str, translation: &str, y, height| BlockLayoutInput {
            block_id: ScreenBlockId::from(id),
            source: id.into(),
            translation: translation.into(),
            bounds: local_rect(10, y, 100, height),
            fragments: vec![],
            fragment_quads: vec![],
            quad: None,
            complete: true,
            confidence_milli: 990,
        };
        let mut pixels = vec![255; 132 * 80 * 4];
        for y in 24..67 {
            for x in 24..108 {
                let row = (26..34).contains(&y) || (41..50).contains(&y) || (57..66).contains(&y);
                if (x < 100 && x % 8 < 3 && row) || (x == 34 && (38..41).contains(&y)) || x == 107 {
                    let offset = (y * 132 + x) * 4;
                    pixels[offset..offset + 3].fill(40);
                }
            }
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 132,
                height: 80,
            },
            132 * 4,
            pixels,
        )
        .unwrap();
        for (lower_top, fits) in [(49, true), (48, false)] {
            let blocks = [
                block("above", "above", 17, 23),
                block("middle", "mid", 33, 24),
                block("below", "below", lower_top, 23),
            ];
            let plan = plan_screen_result_layout_with_frame(
                crop_size(132, 80),
                &blocks,
                ResultViewMode::OnImage,
                LogicalWorkArea {
                    width: 400.0,
                    height: 300.0,
                },
                &FakeMeasurer {
                    height_multiplier: 16.0 / (12.0 * 1.35),
                },
                Some(&frame),
            );
            let middle = &plan.blocks[1];
            assert_eq!(middle.placed && !middle.overflow, fits);
            if fits {
                // At this one position each neighbour shares exactly 4.5 px of leading.
                assert_eq!((middle.y, middle.height), (35.5, 18.0));
            }
            let (image, _) = super::repaired_image(&frame, &plan, (1.0, 1.0));
            let pixels = image.to_rgba8().unwrap();
            let sample = |y: usize| pixels.as_slice()[y * 132 + 32].r;
            assert_eq!(sample(29), 40);
            assert_eq!(sample(60), 40);
            assert_eq!(sample(45), if fits { 255 } else { 40 });
            assert_eq!(
                pixels.as_slice()[38 * 132 + 34].r,
                if fits { 255 } else { 40 }
            );
        }
    }

    #[test]
    fn a_dense_row_can_use_padding_only_after_the_previous_text_is_replaced() {
        let block = |id: &str, translation: &str, y, height| BlockLayoutInput {
            block_id: ScreenBlockId::from(id),
            source: id.into(),
            translation: translation.into(),
            bounds: local_rect(10, y, 100, height),
            fragments: vec![],
            fragment_quads: vec![],
            quad: None,
            complete: true,
            confidence_milli: 990,
        };
        let mut pixels = vec![255; 132 * 72 * 4];
        for y in 0..72 {
            for x in 10..110 {
                let stem = (24..100).contains(&x) && x % 8 < 3;
                let row = (14..22).contains(&y) || (30..38).contains(&y) || (46..54).contains(&y);
                if (stem && row) || (x == 107 && (18..50).contains(&y)) {
                    let offset = (y * 132 + x) * 4;
                    pixels[offset..offset + 3].fill(40);
                }
            }
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 132,
                height: 72,
            },
            132 * 4,
            pixels,
        )
        .unwrap();
        for previous_replaced in [false, true] {
            let blocks = [
                block("top", if previous_replaced { "up" } else { "top" }, 9, 27),
                block("middle", "mid", 24, 23),
                block("keep", "keep", 39, 24),
            ];
            let plan = plan_screen_result_layout_with_frame(
                crop_size(132, 72),
                &blocks,
                ResultViewMode::OnImage,
                LogicalWorkArea {
                    width: 400.0,
                    height: 300.0,
                },
                &normal_measurer(),
                Some(&frame),
            );
            let previous = &plan.blocks[0];
            let current = &plan.blocks[1];
            assert_eq!(previous.placed, previous_replaced);
            assert_eq!(current.placed && !current.overflow, previous_replaced);
            if previous_replaced {
                let visible = (previous.x, previous.y, previous.width, previous.height);
                assert!(!super::label_is_clear(
                    visible,
                    1,
                    Some(0),
                    &plan.source_fragments,
                    &plan.blocks[..1],
                    super::LEADING_OVERLAP,
                ));
                assert!(
                    plan.masks
                        .iter()
                        .any(|mask| mask.block_id == current.block_id)
                );
            }
            let (rebuilt, _) = super::repaired_image(&frame, &plan, (1.0, 1.0));
            let buffer = rebuilt.to_rgba8().unwrap();
            let pixel = |x: usize, y: usize| buffer.as_slice()[y * 132 + x].r;
            assert_eq!(pixel(32, 33), if previous_replaced { 255 } else { 40 });
            assert_eq!(pixel(32, 49), 40, "keep the next line's glyph");
            assert_eq!(pixel(107, 47), 40, "keep the foreground in the next box");
        }
    }

    #[test]
    fn tilted_paragraph_uses_line_height_for_font_and_exact_strips_for_masks() {
        use rust_protocol::{PhysicalPoint, PhysicalQuad};
        let quad = |points: [(i32, i32); 4]| PhysicalQuad {
            points: points.map(|(x, y)| PhysicalPoint { x, y }),
        };
        let first = quad([(100, 80), (700, 200), (694, 230), (94, 110)]);
        let second = quad([(92, 120), (692, 240), (686, 270), (86, 150)]);
        let envelope = quad([(100, 80), (700, 200), (686, 270), (86, 150)]);
        let block = BlockLayoutInput {
            block_id: ScreenBlockId::from("paragraph"),
            source: "A paragraph with two separate lines of text".into(),
            translation: "Перевод абзаца сохраняет наклон обеих строк текста.".into(),
            bounds: local_rect(86, 80, 614, 190),
            fragments: vec![local_rect(94, 80, 606, 150), local_rect(86, 120, 606, 150)],
            quad: Some(envelope),
            fragment_quads: vec![first, second],
            complete: true,
            confidence_milli: 960,
        };
        let plan = plan_screen_result_layout(
            crop_size(900, 500),
            std::slice::from_ref(&block),
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 1000.0,
                height: 700.0,
            },
            &normal_measurer(),
        );
        let row = &plan.blocks[0];
        assert!(row.placed && !row.overflow);
        assert!((row.angle - 11.31).abs() < 0.1);
        assert!(
            row.font_size < 25.0,
            "the paragraph AABB must not define font size"
        );
        assert!(plan.masks.is_empty());
        assert_eq!(plan.oriented_masks, vec![first, second]);
        let original = plan_screen_result_layout(
            crop_size(900, 500),
            &[block],
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 1000.0,
                height: 700.0,
            },
            &normal_measurer(),
        );
        assert!(original.oriented_masks.is_empty());
        assert!(!original.blocks[0].placed);
    }

    #[test]
    fn tilted_wrapped_paragraph_uses_actual_slint_height_without_shrinking_to_minimum() {
        use rust_protocol::{PhysicalPoint, PhysicalQuad};
        use slint::ComponentHandle;
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("skia".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.show().unwrap();
        let quad = |points: [(i32, i32); 4]| PhysicalQuad {
            points: points.map(|(x, y)| PhysicalPoint { x, y }),
        };
        let first = quad([(100, 80), (700, 200), (692, 240), (92, 120)]);
        let second = quad([(90, 130), (690, 250), (682, 290), (82, 170)]);
        let block = BlockLayoutInput {
            block_id: ScreenBlockId::from("wrapped"),
            source: "A paragraph containing several words which need to wrap into two lines.".into(),
            translation: "Перевод длинного абзаца должен сохранять читаемый размер шрифта и переноситься на следующую строку.".into(),
            bounds: local_rect(82, 80, 618, 210),
            fragments: vec![local_rect(92, 80, 608, 160), local_rect(82, 130, 608, 160)],
            quad: Some(quad([(100, 80), (700, 200), (682, 290), (82, 170)])),
            fragment_quads: vec![first, second],
            complete: true,
            confidence_milli: 960,
        };
        let measured = super::Measurements::default();
        let measurer = super::SlintScreenTextMeasurer {
            window: &window,
            measured: &measured,
        };
        let measured = measurer.measure(&block.translation, 600.0, 22.0, false);
        assert!(
            measured.width > 600.0,
            "fixture must exercise Slint intrinsic width"
        );
        assert!(measured.height < 90.0, "wrapped text fits the paragraph");
        let plan = plan_screen_result_layout(
            crop_size(900, 500),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 1000.0,
                height: 700.0,
            },
            &measurer,
        );
        assert!(
            plan.blocks[0].font_size > 18.0,
            "a fitting paragraph must remain readable"
        );
        assert!(!plan.blocks[0].overflow);
    }

    #[test]
    fn failed_numeric_block_keeps_its_pixels_and_has_a_visible_failure_marker() {
        let blocks = [BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("cooldown"),
            source: "30".into(),
            translation: String::new(),
            bounds: local_rect(100, 25, 35, 26),
            fragments: vec![local_rect(100, 25, 35, 26)],
            complete: false,
            confidence_milli: 1000,
        }];
        let plan = plan_screen_result_layout(
            crop_size(483, 232),
            &blocks,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 1280.0,
                height: 720.0,
            },
            &normal_measurer(),
        );
        assert!(
            plan.blocks[0].not_placeable,
            "every failed block needs a visible marker"
        );
        assert!(!plan.blocks[0].replace_source);
        assert!(
            plan.masks.is_empty(),
            "failed source pixels must remain intact"
        );
    }

    #[test]
    fn in_place_arc_lightning_keeps_overlapping_ocr_rows_at_their_source() {
        // Recorded Arc Lightning description: the OCR rectangles already overlap.
        let blocks = [
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("description"),
                source: "Hurls a bolt of lightning that leaps through nearby enemy units that"
                    .into(),
                translation:
                    "Бросает молнию, которая перепрыгивает через nearby вражеские юниты, что".into(),
                bounds: local_rect(134, 44, 506, 32),
                fragments: vec![local_rect(134, 44, 506, 32)],
                complete: true,
                confidence_milli: 980,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("damage"),
                source: "deal damage.".into(),
                translation: "наносит урон.".into(),
                bounds: local_rect(133, 66, 108, 33),
                fragments: vec![local_rect(133, 66, 108, 33)],
                complete: true,
                confidence_milli: 980,
            },
        ];
        let plan = plan_screen_result_layout(
            crop_size(673, 427),
            &blocks,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 705.0,
                height: 497.0,
            },
            &normal_measurer(),
        );

        for (row, (x, y)) in plan.blocks.iter().zip([(134.0, 44.0), (133.0, 66.0)]) {
            assert!(row.placed && !row.callout && !row.not_placeable);
            assert_eq!(row.x, x);
            assert!(row.y >= y && row.y - y < 12.0);
        }
        assert!(!text_collides(&plan.blocks[0], &plan.blocks[1]));
        assert_eq!((plan.content_width, plan.content_height), (673, 427));
        assert!(plan.connectors.is_empty());
        assert_eq!(plan.masks.len(), 2);
    }

    #[test]
    fn in_place_translation_grows_from_its_source_without_an_external_panel() {
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("immunity"),
            source: "PIERCES SPELL IMMUNITY: No".into(),
            translation: "ПРОБИВАЕТ ИММУНИТЕТ К МАГИИ: Нет".into(),
            bounds: local_rect(331, 153, 205, 23),
            fragments: vec![local_rect(331, 153, 187, 23), local_rect(512, 158, 24, 15)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout(
            crop_size(673, 427),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 705.0,
                height: 497.0,
            },
            &normal_measurer(),
        );
        let row = &plan.blocks[0];
        assert!(row.placed && !row.callout && !row.not_placeable);
        assert_eq!((row.x, row.y), (331.0, 153.0));
        assert!(row.width > 205.0 || row.height > 23.0);
        let measured =
            normal_measurer().measure(&row.translation, row.width - 8.0, row.font_size, false);
        assert!(measured.height + super::TEXT_VERTICAL_PADDING <= row.height + 0.5);
        assert!(row.x + row.width <= 673.0 && row.y + row.height <= 427.0);
        assert_eq!((plan.content_width, plan.content_height), (673, 427));
        assert!(plan.connectors.is_empty());
    }

    /// A dark capture with light vertical strokes standing in for glyphs.
    fn strokes(width: u32, height: u32, rows: &[(u32, u32, u32, u32, u32)]) -> RgbaFrame {
        let mut frame = page(width, height, [18, 20, 26]);
        for &(top, bottom, left, right, stroke) in rows {
            for y in top..bottom {
                for x in (left..right).filter(|x| (x - left) % 10 < stroke) {
                    let offset = (y * frame.stride + x * 4) as usize;
                    frame.pixels[offset..offset + 3].copy_from_slice(&[236, 232, 222]);
                }
            }
        }
        frame
    }

    #[test]
    fn translations_take_the_size_and_weight_of_the_source_glyphs() {
        // A capitals heading with 21 px glyphs and heavy strokes above body
        // text with 12 px glyphs (ascenders and descenders) and thin ones.
        let frame = strokes(673, 427, &[(20, 41, 140, 340, 4), (54, 66, 140, 600, 1)]);
        let heading = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("arc-title"),
            source: "ARC LIGHTNING".into(),
            translation: "Дуговая молния".into(),
            bounds: local_rect(136, 14, 211, 33),
            fragments: vec![local_rect(136, 14, 211, 33)],
            complete: true,
            confidence_milli: 980,
        };
        let body = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("arc-body"),
            source: "Hurls a bolt of lightning that leaps through nearby enemy units".into(),
            translation: "Бросает молнию, которая перепрыгивает через ближайших врагов".into(),
            bounds: local_rect(134, 49, 470, 22),
            fragments: vec![local_rect(134, 49, 470, 22)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout_with_frame(
            crop_size(673, 427),
            &[heading, body],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 1280.0,
                height: 720.0,
            },
            &normal_measurer(),
            Some(&frame),
        );
        assert_eq!((plan.image_width, plan.image_height), (673.0, 427.0));
        let (heading, body) = (&plan.blocks[0], &plan.blocks[1]);
        // 21 px capitals are a 29 px font; it may step down to fit.
        assert!(
            heading.font_size >= 0.7 * 21.0 / 0.72,
            "{}",
            heading.font_size
        );
        assert!(heading.font_size > body.font_size);
        assert!(heading.bold && !body.bold);
        assert_eq!(heading.display_translation, "ДУГОВАЯ МОЛНИЯ");
        assert_eq!(heading.source_ink, Some([236, 232, 222]));
        // Each label starts where its glyphs start and sits on their
        // baseline (one line: the label's height is that line plus padding).
        assert_eq!(heading.x, 136.0);
        let line = heading.height - super::TEXT_VERTICAL_PADDING;
        let baseline = heading.y + super::TEXT_VERTICAL_PADDING / 2.0 + super::ASCENT_SHARE * line;
        assert!(
            (baseline - 41.0).abs() <= 1.0,
            "heading baseline {baseline}"
        );
        assert!(!text_collides(heading, body));
    }

    struct RecordingMeasurer {
        measured: RefCell<Vec<String>>,
    }

    impl ScreenTextMeasurer for RecordingMeasurer {
        fn measure(&self, text: &str, width: f32, font_size: f32, bold: bool) -> LogicalTextSize {
            self.measured.borrow_mut().push(text.to_owned());
            FakeMeasurer {
                height_multiplier: 1.0,
            }
            .measure(text, width, font_size, bold)
        }
    }

    #[test]
    fn dual_mode_measures_the_actual_source_and_translation_projection() {
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("dual"),
            source: "Cooldown".to_owned(),
            translation: "Перезарядка".to_owned(),
            bounds: local_rect(10, 10, 220, 60),
            fragments: vec![local_rect(10, 10, 220, 60)],
            complete: true,
            confidence_milli: 980,
        };
        let measurer = RecordingMeasurer {
            measured: RefCell::new(Vec::new()),
        };

        let plan = plan_screen_result_layout(
            crop_size(300, 120),
            &[block],
            ResultViewMode::Dual,
            LogicalWorkArea {
                width: 557.0,
                height: 280.0,
            },
            &measurer,
        );

        assert!(plan.blocks[0].placed);
        assert!(
            measurer
                .measured
                .borrow()
                .iter()
                .any(|text| text == "Cooldown\nПерезарядка")
        );
    }

    #[test]
    fn dual_keeps_complete_review_pairs_outside_overlapping_source_controls() {
        let translation = "Эту клавиатуру можно настроить с помощью программы. ".repeat(5);
        for (width, height, body, sentence) in [
            (
                439,
                222,
                local_rect(14, 94, 403, 67),
                "The keyboard can be configured through its software. ",
            ),
            (
                772,
                294,
                local_rect(158, 109, 581, 61),
                "El teclado permite configurar las teclas y el mando. ",
            ),
        ] {
            let source = sentence.repeat(5);
            let block = |id: &str, source: &str, target: &str, bounds| BlockLayoutInput {
                block_id: ScreenBlockId::from(id),
                source: source.to_owned(),
                translation: target.to_owned(),
                bounds,
                fragments: vec![bounds],
                quad: None,
                fragment_quads: Vec::new(),
                complete: true,
                confidence_milli: 980,
            };
            let last_line_y = body.y + body.height as i32 - 19;
            let blocks = [
                block("body", &source, &translation, body),
                block(
                    "link",
                    "Читать ещё",
                    "Читать ещё",
                    local_rect(body.x + body.width as i32 - 80, last_line_y, 80, 19),
                ),
                block(
                    "count",
                    "2",
                    "2",
                    local_rect(body.x, last_line_y + 32, 20, 18),
                ),
            ];
            let layout = |mode| {
                plan_screen_result_layout(
                    crop_size(width, height),
                    &blocks,
                    mode,
                    LogicalWorkArea {
                        width: 1400.0,
                        height: 800.0,
                    },
                    &normal_measurer(),
                )
            };
            let dual = layout(ResultViewMode::Dual);
            let row = &dual.blocks[0];
            assert!(row.dual_pair && row.editable_source && !row.replace_source && !row.overflow);
            assert_eq!(row.source, source);
            assert_eq!(row.display_translation, translation);
            assert!(dual.blocks[1..].iter().all(|control| !control.dual_pair));
            assert!(dual.masks.is_empty() && dual.unplaceable_rows.is_empty());
            assert_eq!(dual.blocks.len(), blocks.len());
            assert!(dual.content_width >= width + 320);
            let on_image = layout(ResultViewMode::OnImage);
            assert!(on_image.blocks[0].dual_pair && !on_image.blocks[0].replace_source);
            assert_eq!(on_image.blocks[0].display_translation, translation);
            assert!(on_image.blocks[1..].iter().all(|row| !row.dual_pair));
            assert_eq!(on_image.content_width, width);
            assert!(on_image.masks.is_empty());
            assert!(
                layout(ResultViewMode::Original)
                    .blocks
                    .iter()
                    .all(|row| !row.dual_pair)
            );
        }
    }

    #[test]
    fn dual_pair_reflows_beside_or_below_the_image_and_uses_the_same_editor() {
        #[cfg(debug_assertions)]
        use i_slint_backend_testing::{AccessibleRole, ElementHandle};
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel,
            platform::{PointerEventButton, WindowEvent, update_timers_and_animations},
        };
        use std::{cell::Cell, rc::Rc};

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        let source = "The configuration file controls the keys. ".repeat(7);
        let target = "Файл конфигурации задаёт назначение клавиш. ".repeat(7);
        let (source, target) = (source.trim_end(), target.trim_end());
        window.set_screen_view_mode(2);
        window.set_screen_image_content_width(439.0);
        window.set_screen_image_content_height(222.0);
        window.set_screen_total_content_height(222.0);
        window.set_screen_content_height(207.0);
        window.set_screen_blocks(ModelRc::new(VecModel::from(vec![
            crate::ScreenBlockOverlay::default(),
            crate::ScreenBlockOverlay {
                source: source.into(),
                translation: target.into(),
                dual_pair: true,
                editable_source: true,
                source_x: 14.0,
                source_y: 94.0,
                source_width: 403.0,
                source_height: 67.0,
                ..Default::default()
            },
        ])));
        let edited = Rc::new(Cell::new(-1));
        let observed = edited.clone();
        window.on_screen_block_edit_requested(move |index| observed.set(index));
        window.show().unwrap();
        let render = || {
            window.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(0.0, 40.0),
            });
            update_timers_and_animations();
            window.window().take_snapshot().unwrap()
        };
        let pair_top = |frame: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            // Sample the plate inside the right margin, beyond the wrapped text.
            let width = frame.width() as usize;
            let x = width - 18;
            let footer = window.get_screen_notice_height() as usize;
            (38..(frame.height() as usize).saturating_sub(footer + 8)).find(|y| {
                let offset = (y * width + x) * 4;
                frame.as_bytes()[offset..offset + 3] == [29, 32, 37]
            })
        };
        let click = |x, y| {
            let position = LogicalPosition::new(x, y);
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        let open_pair_editor = |frame: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            edited.set(-1);
            window.set_screen_selected_block(-1);
            let x = frame.width() as f32 - 40.0;
            let y = pair_top(frame).expect("missing scrolled pair") as f32 + 8.0;
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
            click(x, y);
            assert_eq!(window.get_screen_selected_block(), 1);
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(80));
            click(x, y);
            assert_eq!(
                edited.get(),
                1,
                "pair editor in mode {}",
                window.get_screen_view_mode()
            );
        };
        #[cfg(debug_assertions)]
        let find = |label: &str, role: AccessibleRole| {
            ElementHandle::find_by_accessible_label(&window, label)
                .find(|element| element.accessible_role() == Some(role))
                .unwrap_or_else(|| {
                    panic!(
                        "missing {role:?} for {label:?} at size {:?}",
                        window.window().size()
                    )
                })
        };
        window.window().set_size(LogicalSize::new(1000.0, 490.0));
        assert!(pair_top(&render()).unwrap() < 100);
        #[cfg(debug_assertions)]
        let wide_height = {
            let wide_pair = find(target, AccessibleRole::Button);
            assert!(wide_pair.absolute_position().x >= 439.0);
            let wide_height = wide_pair.size().height;
            assert!(wide_height > 40.0);
            let original = find(source, AccessibleRole::Text);
            let translated = find(target, AccessibleRole::Text);
            assert!(
                translated.absolute_position().y
                    >= original.absolute_position().y + original.size().height + 7.5
            );
            wide_height
        };
        window.window().set_size(LogicalSize::new(400.0, 470.0));
        let narrow_top = pair_top(&render()).unwrap();
        assert!(narrow_top >= 38 + 222);
        #[cfg(debug_assertions)]
        let start_x = {
            let narrow = find(target, AccessibleRole::Button);
            assert!(narrow.absolute_position().y >= 222.0);
            assert!(narrow.size().height > wide_height);
            narrow.absolute_position().x
        };
        let scroll = |delta_x, delta_y| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(100.0, 140.0),
                    delta_x,
                    delta_y,
                });
            render()
        };
        assert_eq!(pair_top(&scroll(-10_000.0, 0.0)), Some(narrow_top));
        assert!(window.get_screen_scroll_x() > 0.0);
        #[cfg(debug_assertions)]
        assert!(
            (find(target, AccessibleRole::Button).absolute_position().x - start_x).abs() <= 1.0
        );
        window.window().set_size(LogicalSize::new(400.0, 245.0));
        let scrolled_dual = scroll(0.0, -10_000.0);
        assert!(window.get_screen_scroll_offset() > 0.0);
        #[cfg(debug_assertions)]
        {
            let pair = find(target, AccessibleRole::Button);
            assert!(pair.absolute_position().y + pair.size().height <= 246.0);
            pair.invoke_accessible_default_action();
            assert_eq!(edited.get(), 1);
        }
        open_pair_editor(&scrolled_dual);

        window.set_screen_view_mode(3);
        window.set_screen_has_overflow_pairs(true);
        window.set_screen_selected_block(-1);
        window.set_screen_total_content_height(260.0);
        window.window().set_size(LogicalSize::new(1000.0, 490.0));
        window.invoke_screen_restore_scroll(0.0, 0.0);
        assert!(pair_top(&render()).unwrap() >= 38 + 260);
        assert_eq!(window.get_screen_notice_height(), 52.0);
        #[cfg(debug_assertions)]
        {
            let image_pair = find(target, AccessibleRole::Button);
            assert!(image_pair.absolute_position().x <= 24.0);
            assert!(image_pair.absolute_position().y >= 260.0);
        }
        window.window().set_size(LogicalSize::new(400.0, 245.0));
        assert!(pair_top(&render()).is_none());
        let revealed_pair = scroll(0.0, -10_000.0);
        assert!(window.get_screen_scroll_offset() > 0.0);
        #[cfg(debug_assertions)]
        {
            edited.set(-1);
            find(target, AccessibleRole::Button).invoke_accessible_default_action();
            assert_eq!(edited.get(), 1);
        }
        open_pair_editor(&revealed_pair);

        window.set_screen_view_mode(1);
        assert!(pair_top(&render()).is_none());
        assert_eq!(window.get_screen_notice_height(), 0.0);
        #[cfg(debug_assertions)]
        assert!(
            !ElementHandle::find_by_accessible_label(&window, target)
                .any(|element| element.accessible_role() == Some(AccessibleRole::Button))
        );
    }

    #[test]
    fn overflow_grows_a_local_box_without_detaching_the_translation() {
        let long = "A translation that needs more room than its source region can safely provide"
            .repeat(4);
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("safe"),
            source: "Short".to_owned(),
            translation: long,
            bounds: local_rect(40, 40, 80, 24),
            fragments: vec![local_rect(40, 40, 80, 24)],
            complete: true,
            confidence_milli: 980,
        };

        let plan = plan_screen_result_layout(
            crop_size(400, 200),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 432.0,
                height: 270.0,
            },
            &normal_measurer(),
        );

        let row = &plan.blocks[0];
        assert!(row.placed && !row.callout);
        assert_eq!((row.x, row.y), (40.0, 40.0));
        assert_eq!(plan.content_height as f32, plan.image_height);
        assert_eq!(plan.masks.len(), 1);
        assert_eq!(plan.masks[0].x, row.source_x);
    }

    #[test]
    fn translated_zeus_rows_are_visible_even_when_russian_exceeds_ocr_boxes() {
        let blocks = vec![
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("description"),
                source: "Hurls a bolt of lightning that leaps through nearby enemy units that"
                    .to_owned(),
                translation:
                    "Бросает молнию, которая перепрыгивает через ближайших вражеских юнитов"
                        .to_owned(),
                bounds: local_rect(135, 47, 506, 31),
                fragments: vec![local_rect(135, 47, 506, 31)],
                complete: true,
                confidence_milli: 956,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("description-continuation"),
                source: "deal damage.".to_owned(),
                translation: "наносит урон.".to_owned(),
                bounds: local_rect(135, 68, 108, 33),
                fragments: vec![local_rect(135, 68, 108, 33)],
                complete: true,
                confidence_milli: 969,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("damage-type"),
                source: "DAMAGE TYPE: Magical".to_owned(),
                translation: "ТИП УРОНА: Магический".to_owned(),
                bounds: local_rect(30, 198, 159, 21),
                fragments: vec![local_rect(30, 198, 159, 21)],
                complete: true,
                confidence_milli: 980,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("mana-number"),
                source: "85 / 90 / 95 / 100".to_owned(),
                translation: "85 / 90 / 95 / 100".to_owned(),
                bounds: local_rect(510, 350, 130, 24),
                fragments: vec![local_rect(510, 350, 130, 24)],
                complete: true,
                confidence_milli: 980,
            },
        ];
        let plan = plan_screen_result_layout(
            crop_size(678, 429),
            &blocks,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 710.0,
                height: 500.0,
            },
            &normal_measurer(),
        );

        for id in ["description", "damage-type"] {
            let block = plan
                .blocks
                .iter()
                .find(|block| block.block_id.as_str() == id)
                .unwrap();
            assert!(block.placed, "{id} must have a visible Russian translation");
            assert!(
                !block.not_placeable,
                "{id} must not fall back to outlined English"
            );
            assert!(plan.masks.iter().any(|mask| mask.block_id.as_str() == id));
        }
        assert!(!plan.blocks[3].replace_source);
        assert!(
            plan.masks
                .iter()
                .all(|mask| mask.block_id.as_str() != "mana-number")
        );
        assert!(plan.connectors.is_empty());
        assert!(plan.blocks.iter().all(|row| !row.callout));
    }

    #[test]
    fn in_place_translation_does_not_search_for_a_distant_dark_patch() {
        let mut pixels = vec![16_u8; 400 * 250 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        for y in 0..90 {
            for x in 0..90 {
                let pixel = &mut pixels[(y * 400 + x) * 4..][..4];
                pixel[..3].fill(240);
            }
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 400,
                height: 250,
            },
            400 * 4,
            pixels,
        )
        .unwrap();
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("long-description"),
            source: "Short source".to_owned(),
            translation:
                "Длинный перевод текста, которому нужно больше места, но значок закрывать нельзя"
                    .to_owned(),
            bounds: local_rect(100, 25, 180, 22),
            fragments: vec![local_rect(100, 25, 180, 22)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout_with_frame(
            crop_size(400, 250),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 432.0,
                height: 320.0,
            },
            &normal_measurer(),
            Some(&frame),
        );
        let row = &plan.blocks[0];
        assert!(!row.callout && row.placed);
        assert_eq!((row.x, row.y), (100.0, 25.0));
        assert!(row.y + row.height <= plan.image_height);
        assert!(row.x >= 90.0 || row.y >= 90.0);
        assert_eq!(plan.content_height as f32, plan.image_height);
    }

    #[test]
    fn bright_image_keeps_translation_at_the_source() {
        let mut pixels = vec![240_u8; 400 * 250 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 400,
                height: 250,
            },
            400 * 4,
            pixels,
        )
        .unwrap();
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("long-description"),
            source: "Short source".to_owned(),
            translation:
                "Длинный перевод текста, которому нужно больше места, чем есть у исходной строки"
                    .to_owned(),
            bounds: local_rect(100, 25, 180, 22),
            fragments: vec![local_rect(100, 25, 180, 22)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout_with_frame(
            crop_size(400, 250),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 432.0,
                height: 320.0,
            },
            &normal_measurer(),
            Some(&frame),
        );
        let row = &plan.blocks[0];
        assert!(!row.callout && row.placed);
        assert_eq!((row.x, row.y), (100.0, 25.0));
        assert_eq!(plan.content_height as f32, plan.image_height);
        assert!(plan.viewport_height <= 250);
    }

    #[test]
    fn dual_in_place_label_reserves_height_for_both_source_and_translation() {
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("long-description"),
            source: "An English sentence that spans several lines when shown in a narrow card"
                .to_owned(),
            translation: "Русское предложение, которое также занимает несколько строк".to_owned(),
            bounds: local_rect(100, 25, 100, 20),
            fragments: vec![local_rect(100, 25, 100, 20)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout(
            crop_size(300, 180),
            &[block],
            ResultViewMode::Dual,
            LogicalWorkArea {
                width: 332.0,
                height: 250.0,
            },
            &normal_measurer(),
        );
        let row = &plan.blocks[0];
        assert!(row.placed && !row.callout);
        let rendered = format!("{}\n{}", row.source, row.translation);
        let measured = normal_measurer().measure(
            &rendered,
            (row.width - super::TEXT_HORIZONTAL_PADDING).max(1.0),
            row.font_size,
            false,
        );
        assert!(
            row.height >= measured.height + super::TEXT_VERTICAL_PADDING,
            "dual label must not clip the source or its translation"
        );
    }

    #[test]
    fn detailed_background_keeps_its_pixels_and_exposes_a_bilingual_pair() {
        let mut pixels = vec![0_u8; 400 * 250 * 4];
        for y in 0..250 {
            for x in 0..400 {
                let value = if ((x / 3) + (y / 3)) % 2 == 0 { 16 } else { 48 };
                let pixel = &mut pixels[(y * 400 + x) * 4..][..4];
                pixel[..3].fill(value);
                pixel[3] = 255;
            }
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 400,
                height: 250,
            },
            400 * 4,
            pixels,
        )
        .unwrap();
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("text"),
            source: "Short".to_owned(),
            translation:
                "Достаточно длинный русский перевод, который не помещается на исходной строке"
                    .to_owned(),
            bounds: local_rect(100, 25, 150, 20),
            fragments: vec![local_rect(100, 25, 150, 20)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout_with_frame(
            crop_size(400, 250),
            &[block],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 432.0,
                height: 320.0,
            },
            &normal_measurer(),
            Some(&frame),
        );
        let row = &plan.blocks[0];
        assert!(!row.placed && !row.callout && !row.replace_source && row.dual_pair);
        assert!(plan.masks.is_empty() && plan.oriented_masks.is_empty());
        let (repaired, _) = super::repaired_image(&frame, &plan, (1.0, 1.0));
        assert_eq!(
            repaired.to_rgba8().unwrap().as_bytes(),
            frame.pixels.as_slice()
        );
    }

    #[test]
    fn original_projection_keeps_original_image_size_without_hidden_callouts() {
        let block = BlockLayoutInput {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from("text"),
            source: "Short".to_owned(),
            translation: "Длинный перевод, который не помещается на месте исходной надписи"
                .to_owned(),
            bounds: local_rect(20, 20, 80, 20),
            fragments: vec![local_rect(20, 20, 80, 20)],
            complete: true,
            confidence_milli: 980,
        };
        let plan = plan_screen_result_layout(
            crop_size(400, 250),
            &[block],
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 432.0,
                height: 320.0,
            },
            &normal_measurer(),
        );
        assert_eq!(plan.content_height as f32, plan.image_height);
        assert!(plan.connectors.is_empty());
        assert!(plan.masks.is_empty());
    }

    #[test]
    fn compact_capture_refits_when_a_notice_leaves_or_returns() {
        use slint::{ComponentHandle, LogicalSize, platform::update_timers_and_animations};

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.set_screen_content_width(348.0);
        window.set_screen_content_height(181.0);
        window.set_screen_total_content_height(181.0);
        window.set_screen_translating(true);
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(348.0, 271.0));
        update_timers_and_animations();
        assert_eq!(window.get_screen_visible_width(), 348.0);
        assert_eq!(window.get_screen_visible_height(), 181.0);

        window.set_screen_notice_height_floor(52.0);
        window.set_screen_translating(false);
        assert_eq!(window.get_screen_visible_height(), 181.0);
        window.set_screen_notice_height_floor(0.0);
        update_timers_and_animations();
        assert_eq!(window.get_screen_visible_height(), 181.0);

        window.set_screen_source_retained(true);
        update_timers_and_animations();
        assert_eq!(window.get_screen_notice_height(), 52.0);
        assert_eq!(window.get_screen_visible_height(), 181.0);

        window.window().set_size(LogicalSize::new(348.0, 320.0));
        window.set_screen_source_retained(false);
        update_timers_and_animations();
        assert_eq!(window.get_screen_visible_height(), 282.0);
    }

    #[test]
    fn live_result_status_preserves_image_origin_and_scale() {
        use i_slint_backend_testing::ElementHandle;
        use rust_protocol::{RequestId, SourceContext};
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize,
            platform::{WindowEvent, update_timers_and_animations},
        };
        use std::sync::Arc;

        i_slint_backend_testing::init_no_event_loop();
        let crop_rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 64,
            height: 8192,
        };
        let frame = RgbaFrame::try_new(crop_rect, 256, vec![255; 256 * 8192]).unwrap();
        let request_id = RequestId::new();
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            capture_id: request_id,
            revision: 1,
            crop: Some(Arc::new(frame)),
            crop_rect,
            blocks: vec![],
            context: SourceContext::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(500.0, 420.0));
        let geometry = || {
            let content = ElementHandle::find_by_element_id(&window, "ScreenImageResult::content")
                .next()
                .unwrap();
            (
                content.absolute_position().y,
                window.get_screen_image_content_height(),
            )
        };
        window.set_screen_translating(true);
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        assert_eq!(window.get_screen_notice_height(), 52.0);
        let initial = geometry();
        let scroll = |delta_y| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(150.0, 150.0),
                    delta_x: 0.0,
                    delta_y,
                });
            update_timers_and_animations();
        };
        scroll(-10_000.0);
        let bottom_before = window.get_screen_scroll_offset();
        assert!(bottom_before > 0.0, "the fixture must overflow the window");
        window.invoke_screen_keep_scroll_at_notice_change();
        window.set_screen_translating(false);
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        update_timers_and_animations();
        assert_eq!(window.get_screen_notice_height(), 0.0);
        assert_eq!(
            window.get_screen_scroll_offset(),
            bottom_before,
            "removing the footer changed the visible rows at the bottom"
        );
        assert_eq!(
            geometry(),
            initial,
            "completion moved or rescaled the captured image"
        );
        scroll(10_000.0);
        assert_eq!(window.get_screen_scroll_offset(), 0.0);
        scroll(-10_000.0);
        let natural_bottom = (window.get_screen_total_content_height()
            - window.get_screen_visible_height())
        .max(0.0);
        assert_eq!(window.get_screen_scroll_offset(), natural_bottom);
        assert!(natural_bottom < bottom_before);

        window.set_screen_translation_notice("Translation failed".into());
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        assert_eq!(window.get_screen_notice_height(), 52.0);
        assert_eq!(geometry(), initial, "the failure notice moved the image");
    }

    #[test]
    fn refreshes_reuse_unchanged_pixels_and_show_the_same_picture_as_a_new_window() {
        use std::sync::Arc;

        use rust_protocol::{BlockCompletion, RequestId, SourceContext};
        use slint::Model;

        use crate::screen_result::{ScreenResultBlockSnapshot, ScreenResultSnapshot};

        i_slint_backend_testing::init_no_event_loop();
        let capture = |paper: u8, ink: u8| {
            let mut pixels = [paper, paper, paper, 255].repeat(400 * 200);
            for row in 0..3 {
                // Separate stems with gaps, like letters of one line.
                for x in (40..200).filter(|x| x % 7 < 3) {
                    for y in row * 50 + 24..row * 50 + 38 {
                        pixels[(y * 400 + x) * 4..][..3].copy_from_slice(&[ink; 3]);
                    }
                }
            }
            let area = PhysicalRect {
                x: 0,
                y: 0,
                width: 400,
                height: 200,
            };
            Arc::new(RgbaFrame::try_new(area, 1_600, pixels).unwrap())
        };
        let request_id = RequestId::new();
        let snapshot =
            |crop: Option<&Arc<RgbaFrame>>, translations: [(&str, bool); 3]| ScreenResultSnapshot {
                source_uncertain: false,
                route_capabilities: None,
                unavailable_provider: None,
                request_id,
                capture_id: request_id,
                revision: 1,
                crop: crop.cloned(),
                crop_rect: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 400,
                    height: 200,
                },
                blocks: translations
                    .into_iter()
                    .enumerate()
                    .map(|(row, (translation, complete))| {
                        let bounds = PhysicalRect {
                            x: 36,
                            y: row as i32 * 50 + 20,
                            width: 168,
                            height: 22,
                        };
                        ScreenResultBlockSnapshot {
                            ocr_readings_disagree: false,
                            quad: None,
                            fragment_quads: Vec::new(),
                            block_id: format!("row-{row}").into(),
                            source: "Several source words".to_owned(),
                            translation: translation.to_owned(),
                            completion: if complete {
                                BlockCompletion::Completed
                            } else {
                                BlockCompletion::Failed
                            },
                            failure_message: None,
                            bounds,
                            fragments: vec![bounds],
                            confidence_milli: 980,
                        }
                    })
                    .collect(),
                context: SourceContext::default(),
                created_unix_ms: 1,
                expires_unix_ms: u64::MAX,
            };
        let new_window = |mode| {
            let window = crate::ScreenTranslationWindow::new().unwrap();
            window.set_screen_view_mode(mode);
            window.set_screen_translating(true);
            window
        };
        let window = new_window(3);
        // Shared buffers keep their address; a copy of the pixels gets a new one.
        type Picture = Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>;
        let address = |picture: &Picture| picture.as_ref().map(|pixels| pixels.as_bytes().as_ptr());
        let bytes = |picture: Picture| picture.map(|pixels| pixels.as_bytes().to_vec());
        let refresh = |snapshot: &ScreenResultSnapshot| {
            window.set_measure_text("nothing measured".into());
            // An expired picture changes the mode, so the new window starts first.
            let fresh = new_window(window.get_screen_view_mode());
            let layouts = super::apply_snapshot(&window, snapshot, None).unwrap();
            assert_eq!(
                layouts,
                super::apply_snapshot(&fresh, snapshot, None).unwrap()
            );
            let shown = |window: &crate::ScreenTranslationWindow| {
                (
                    window.get_screen_blocks().iter().collect::<Vec<_>>(),
                    window.get_screen_paint_blocks().iter().collect::<Vec<_>>(),
                    window.get_screen_use_repaired_image(),
                    bytes(window.get_screen_crop_image().to_rgba8()),
                    bytes(window.get_screen_repaired_image().to_rgba8()),
                )
            };
            assert!(
                shown(&window) == shown(&fresh),
                "the cached picture differs"
            );
            (
                window.get_screen_crop_image().to_rgba8(),
                window.get_screen_repaired_image().to_rgba8(),
                window.get_measure_text() != "nothing measured",
            )
        };

        let page = capture(240, 30);
        let first = snapshot(Some(&page), [("Первый", true), ("", false), ("", false)]);
        let (crop, repaired, measured) = refresh(&first);
        assert!(measured && crop.is_some() && window.get_screen_use_repaired_image());

        let (same_crop, same_repaired, measured) = refresh(&first);
        assert!(!measured, "an unchanged refresh planned the layout again");
        assert_eq!(address(&same_crop), address(&crop));
        assert_eq!(address(&same_repaired), address(&repaired));

        // A partial translation does not replace pixels yet.
        let partial = snapshot(Some(&page), [("Первый", true), ("Вто", false), ("", false)]);
        let (same_crop, same_repaired, _) = refresh(&partial);
        assert_eq!(address(&same_crop), address(&crop));
        assert_eq!(address(&same_repaired), address(&repaired));

        let second = snapshot(
            Some(&page),
            [("Первый", true), ("Второй", true), ("", false)],
        );
        let (same_crop, next_repaired, _) = refresh(&second);
        assert_eq!(address(&same_crop), address(&crop));
        assert_ne!(address(&next_repaired), address(&repaired));

        window.set_screen_view_mode(1);
        let (same_crop, ..) = refresh(&second);
        assert_eq!(address(&same_crop), address(&crop));
        assert!(!window.get_screen_use_repaired_image());
        window.set_screen_view_mode(3);
        refresh(&second);

        // Closing a result clears its pictures; rows alone must not bring them back.
        window.set_screen_crop_image(slint::Image::default());
        window.set_screen_use_repaired_image(false);
        window.set_screen_repaired_image(slint::Image::default());
        refresh(&second);

        // The same geometry over other pixels is another picture.
        refresh(&snapshot(
            Some(&capture(20, 230)),
            [("Первый", true), ("Второй", true), ("", false)],
        ));
        refresh(&snapshot(
            None,
            [("Первый", true), ("Второй", true), ("", false)],
        ));
        assert!(window.get_screen_crop_image().to_rgba8().is_none());
        assert!(window.get_screen_repaired_image().to_rgba8().is_none());
    }

    #[test]
    fn snapshot_rebuilds_the_background_under_replaced_text_and_keeps_the_original() {
        use std::sync::Arc;

        use rust_protocol::{BlockCompletion, RequestId, SourceContext};
        use slint::{ComponentHandle, LogicalSize, Model};

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let crop_rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 400,
            height: 250,
        };
        let mut pixels = vec![240_u8; 400 * 250 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        // Dark "glyphs" in the source row: the underlay must hide them.
        for y in 30..42 {
            for x in 110..270 {
                let offset = (y * 400 + x) * 4;
                pixels[offset..offset + 3].copy_from_slice(&[30, 30, 30]);
            }
        }
        let frame = RgbaFrame::try_new(crop_rect, 400 * 4, pixels).unwrap();
        let request_id = RequestId::new();
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            capture_id: request_id,
            revision: 1,
            crop: Some(Arc::new(frame)),
            crop_rect,
            blocks: vec![crate::screen_result::ScreenResultBlockSnapshot {
                ocr_readings_disagree: true,
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("overflow"),
                source: "Short source".to_owned(),
                translation: "Длинный перевод для читаемой строки на исходном изображении "
                    .repeat(4),
                completion: BlockCompletion::Completed,
                failure_message: None,
                bounds: PhysicalRect {
                    x: 100,
                    y: 25,
                    width: 180,
                    height: 22,
                },
                fragments: vec![PhysicalRect {
                    x: 100,
                    y: 25,
                    width: 180,
                    height: 22,
                }],
                confidence_milli: 980,
            }],
            context: SourceContext::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        let window = crate::ScreenTranslationWindow::new().unwrap();
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        let row = window.get_screen_blocks().row_data(0).unwrap();

        assert!(row.ocr_readings_disagree && !row.low_confidence);
        assert!(row.placed && !row.callout);
        assert_eq!(
            window.get_screen_total_content_height(),
            window.get_screen_image_content_height()
        );
        assert_eq!(window.get_screen_connectors().row_count(), 0);
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(
            window.get_screen_content_width(),
            window.get_screen_content_height() + 38.0,
        ));
        let rendered = window.window().take_snapshot().unwrap();
        let toolbar_pixel = (18 * rendered.width() as usize + 300) * 4;
        assert_eq!(rendered.as_bytes()[toolbar_pixel + 3], 255);
        // The measured label has an opaque local underlay; distant pixels are
        // still the original screenshot, not a panel or connector background.
        let sample = |image: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, x: usize, y: usize| {
            let offset = (y * image.width() as usize + x) * 4;
            image.as_bytes()[offset..offset + 3].to_vec()
        };
        // The picture under the translation is the capture with the source
        // glyphs rebuilt from the page around them: no plate, no dark text.
        assert!(window.get_screen_use_repaired_image());
        let repaired = window
            .get_screen_repaired_image()
            .to_rgba8()
            .expect("the rebuilt capture is a pixel buffer");
        for (x, y) in [(110, 30), (190, 36), (269, 41)] {
            assert_eq!(
                sample(&repaired, x, y),
                [240, 240, 240],
                "glyph pixel ({x},{y})"
            );
        }
        // The translation is drawn straight on it in the source's own ink.
        assert_eq!(row.ink, slint::Color::from_rgb_u8(30, 30, 30));
        assert_eq!(
            row.shadow.alpha(),
            0,
            "dark ink on a light page needs no shadow"
        );
        // This corner is outside both the source glyphs and the label.
        let outside_x = 10;
        let outside_image_y = 10;
        assert!(row.x > outside_x as f32 || row.y > outside_image_y as f32);
        let outside_y = outside_image_y + 38;
        assert_eq!(sample(&rendered, outside_x, outside_y), [240, 240, 240]);

        // ORIG shows the capture itself, glyphs included.
        window.set_screen_view_mode(1);
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        let original = window.window().take_snapshot().unwrap();
        assert!(!window.get_screen_use_repaired_image());
        assert_eq!(sample(&original, 190, 36 + 38), [30, 30, 30]);
    }

    #[test]
    fn fully_clipped_warning_marks_the_clear_side_between_dense_labels() {
        let warning = super::source_warning_occlusion(
            (33.0, 570.0, 97.0, 20.0),
            [(34.0, 553.591, 184.0, 21.0), (34.0, 585.591, 188.0, 21.0)].into_iter(),
        );
        assert!(warning.top && warning.bottom && warning.left && warning.right);
        assert_eq!(
            warning.fallback_width, 1.0,
            "the failed row needs a visible marker"
        );
        assert!(matches!(warning.fallback_x, 0.0 | 96.0));
        assert!(warning.fallback_height >= 8.0);
        assert!(warning.fallback_y >= 5.59);
        assert!(warning.fallback_y + warning.fallback_height <= 14.60);
    }

    #[test]
    fn fully_clipped_warning_can_keep_a_horizontal_segment() {
        let warning = super::source_warning_occlusion(
            (10.0, 20.0, 30.0, 10.0),
            [(8.0, 20.0, 4.0, 10.0), (38.0, 20.0, 4.0, 10.0)].into_iter(),
        );
        assert!(warning.top && warning.bottom && warning.left && warning.right);
        assert_eq!(warning.fallback_height, 1.0);
        assert_eq!(warning.fallback_x, 3.0);
        assert_eq!(warning.fallback_width, 24.0);
        assert!(matches!(warning.fallback_y, 0.0 | 9.0));
    }

    #[test]
    fn warning_does_not_paint_a_fallback_when_no_edge_has_room() {
        let warning = super::source_warning_occlusion(
            (33.0, 570.0, 97.0, 20.0),
            [
                (33.0, 568.0, 97.0, 2.0),
                (33.0, 590.0, 97.0, 2.0),
                (31.0, 570.0, 2.0, 20.0),
                (130.0, 570.0, 2.0, 20.0),
            ]
            .into_iter(),
        );
        assert!(warning.top && warning.bottom && warning.left && warning.right);
        assert_eq!(
            (warning.fallback_width, warning.fallback_height),
            (0.0, 0.0)
        );
    }

    #[test]
    fn selected_translation_outline_keeps_the_preceding_source_pixels() {
        use slint::{
            Color, ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
            VecModel,
        };

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("skia".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.set_screen_view_mode(3);
        window.set_screen_selected_block(-1);
        window.set_screen_image_content_width(520.);
        window.set_screen_image_content_height(222.);
        window.set_screen_total_content_height(222.);
        window.set_screen_translation_notice("Translation result".into());

        // The archived Color: white row has these 41 ink pixels on the next
        // label's top stroke. Move both rows 500px up for the smaller canvas.
        let ink_x = [
            39, 40, 41, 44, 45, 46, 50, 51, 55, 56, 59, 60, 63, 64, 65, 68, 69, 72, 73, 79, 80, 89,
            90, 91, 94, 95, 96, 100, 101, 106, 107, 110, 111, 114, 115, 116, 120, 121, 124, 125,
            126,
        ];
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(520, 222);
        pixels.make_mut_slice().fill([255; 4].into());
        for x in ink_x {
            pixels.make_mut_slice()[84 * 520 + x] = [34, 34, 34, 255].into();
        }
        window.set_screen_crop_image(Image::from_rgba8(pixels));

        let previous = crate::ScreenBlockOverlay {
            source: "Color: white".into(),
            source_x: 33.,
            source_y: 70.,
            source_width: 97.,
            source_height: 20.,
            failed: true,
            not_placeable: true,
            ..Default::default()
        };
        let mut lower = crate::ScreenBlockOverlay {
            source: "Packing included:".into(),
            translation: "Комплектация:".into(),
            x: 34.,
            y: 84.,
            width: 116.,
            height: 23.,
            placed: true,
            replace_source: true,
            copy_ready: true,
            font_size: 13.,
            font_weight: super::REGULAR_WEIGHT,
            ink: Color::from_rgb_u8(34, 34, 34),
            ..Default::default()
        };
        lower.selection_occlusion = super::selection_outline_occlusion(
            (lower.x, lower.y, lower.width, lower.height),
            lower.angle,
            [(
                previous.source_x,
                previous.source_y,
                previous.source_width,
                previous.source_height,
            )]
            .into_iter(),
        );
        assert!(lower.selection_occlusion.top && lower.selection_occlusion.left);
        assert!(!lower.selection_occlusion.right && !lower.selection_occlusion.bottom);
        window.set_screen_blocks(ModelRc::new(VecModel::from(vec![previous, lower])));
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(520., 312.));
        let baseline = window.window().take_snapshot().unwrap();
        window.set_screen_selected_block(1);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
        let selected = window.window().take_snapshot().unwrap();
        let pixel = |image: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize| {
            image.as_slice()[(y + 38) * image.width() as usize + x]
        };
        for x in ink_x {
            let before = pixel(&baseline, x, 84);
            assert_eq!([before.r, before.g, before.b, before.a], [34, 34, 34, 255]);
            assert_eq!(
                pixel(&selected, x, 84),
                before,
                "selected lower block repainted source at x={x}"
            );
        }
        let visible_safe_side = (91..105).filter(|&y| {
            let pixel = pixel(&selected, 149, y);
            pixel.r.saturating_sub(pixel.g) > 35 && pixel.r.saturating_sub(pixel.b) > 35
        });
        assert!(
            visible_safe_side.count() >= 8,
            "selected lower block lost its red cue"
        );
    }

    #[test]
    fn failed_outline_keeps_safe_edges_around_a_nearby_translation() {
        use slint::{
            Color, ComponentHandle, Image, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
            VecModel,
        };

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("skia".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.set_screen_view_mode(3);
        window.set_screen_selected_block(-1);
        window.set_screen_image_content_width(520.);
        window.set_screen_image_content_height(222.);
        window.set_screen_total_content_height(222.);
        window.set_screen_translation_notice("Translation result".into());

        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(520, 222);
        pixels.make_mut_slice().fill([255; 4].into());
        for pixel in &mut pixels.make_mut_slice()[90 * 520 + 80..90 * 520 + 101] {
            *pixel = [45, 45, 45, 255].into();
        }
        window.set_screen_crop_image(Image::from_rgba8(pixels));

        // Use the real paint and OCR rectangles from the five-row keyboard crop.
        let prior = crate::ScreenBlockOverlay {
            block_id: "ready".into(),
            source: "Dimensions: 148*117*72*35mm".into(),
            translation: "Размеры: 148*117*72*35мм".into(),
            x: 34.,
            y: 63.591,
            width: 184.,
            height: 21.,
            placed: true,
            replace_source: true,
            copy_ready: true,
            font_size: 14.1,
            font_weight: super::REGULAR_WEIGHT,
            ink: Color::from_rgb_u8(67, 67, 67),
            ..Default::default()
        };
        let mut failed = crate::ScreenBlockOverlay {
            block_id: "failed".into(),
            source: "Color: white".into(),
            source_x: 32.,
            source_y: 78.,
            source_width: 99.,
            source_height: 23.,
            ..Default::default()
        };
        let set_rows = |first, second| {
            window.set_screen_blocks(ModelRc::new(VecModel::from(vec![first, second])));
        };
        set_rows(prior.clone(), failed.clone());
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(520., 312.));
        let partial = window.window().take_snapshot().unwrap();
        let pixel = |image: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize| {
            let offset = (((y + 38) * image.width() as usize) + x) * 4;
            <[u8; 4]>::try_from(&image.as_bytes()[offset..offset + 4]).unwrap()
        };
        assert!(
            (38..130)
                .filter(|&x| pixel(&partial, x, 78)[0] < 128)
                .count()
                >= 3,
            "expected visible ink on the overlaid outline lane"
        );

        failed.failed = true;
        failed.not_placeable = true;
        failed.warning_occlusion = super::source_warning_occlusion(
            (
                failed.source_x,
                failed.source_y,
                failed.source_width,
                failed.source_height,
            ),
            [(prior.x, prior.y, prior.width, prior.height)].into_iter(),
        );
        assert!(failed.warning_occlusion.top && failed.warning_occlusion.right);
        assert!(!failed.warning_occlusion.bottom && !failed.warning_occlusion.left);
        set_rows(prior.clone(), failed.clone());
        let terminal = window.window().take_snapshot().unwrap();
        assert!(
            (38..130).all(|x| pixel(&partial, x, 78) == pixel(&terminal, x, 78)),
            "failure outline repainted the neighbouring translation"
        );
        assert_eq!(pixel(&terminal, 90, 90), [45, 45, 45, 255]);
        assert_eq!(pixel(&terminal, 32, 90), [215, 164, 91, 255]);
        assert_eq!(pixel(&terminal, 80, 100), [215, 164, 91, 255]);

        #[cfg(debug_assertions)]
        {
            use std::{cell::Cell, rc::Rc};

            use i_slint_backend_testing::{AccessibleRole, ElementHandle};

            let edited = Rc::new(Cell::new(-1));
            let observed = edited.clone();
            window.on_screen_block_edit_requested(move |index| observed.set(index));
            ElementHandle::find_by_accessible_label(&window, "Not translated: Color: white")
                .find(|element| element.accessible_role() == Some(AccessibleRole::Button))
                .expect("failed row must retain its accessible editor action")
                .invoke_accessible_default_action();
            assert_eq!(edited.get(), 1);
        }

        // In the long archive the labels on both sides clip all four full
        // strokes. A short part of a vertical stroke still fits between them.
        let mut upper = prior;
        upper.y = 53.591;
        let mut lower = upper.clone();
        lower.block_id = "next".into();
        lower.translation = "Упаковка включает в себя:".into();
        lower.y = 85.591;
        lower.width = 188.;
        failed.source_x = 33.;
        failed.source_y = 70.;
        failed.source_width = 97.;
        failed.source_height = 20.;
        failed.warning_occlusion = super::source_warning_occlusion(
            (33., 70., 97., 20.),
            [&upper, &lower]
                .into_iter()
                .map(|row| (row.x, row.y, row.width, row.height)),
        );
        let outline = &failed.warning_occlusion;
        assert!(outline.top && outline.bottom && outline.left && outline.right);
        let mark_x = (failed.source_x + outline.fallback_x) as usize;
        assert!(matches!(mark_x, 33 | 129));
        let dense_rows = |middle| {
            window.set_screen_blocks(ModelRc::new(VecModel::from(vec![
                upper.clone(),
                middle,
                lower.clone(),
            ])));
        };
        let mut unmarked = failed.clone();
        unmarked.not_placeable = false;
        dense_rows(unmarked);
        let original = window.window().take_snapshot().unwrap();
        dense_rows(failed);
        let marked = window.window().take_snapshot().unwrap();
        assert_eq!(pixel(&marked, mark_x, 80), [215, 164, 91, 255]);
        assert_ne!(pixel(&original, mark_x, 80), pixel(&marked, mark_x, 80));
        for y in 53..107 {
            for x in 33..222 {
                if x != mark_x || !(75..85).contains(&y) {
                    assert_eq!(pixel(&marked, x, y), pixel(&original, x, y), "at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn snapshot_without_safe_background_keeps_pixels_and_renders_opaque_fallback() {
        use std::sync::Arc;

        use rust_protocol::{
            BlockCompletion, PhysicalPoint, PhysicalQuad, RequestId, SourceContext,
        };
        use slint::{ComponentHandle, LogicalSize, Model};

        // Headless Skia renders the production rotation; the minimal software
        // renderer ignores it and could not verify this label's actual plate.
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("skia".into()),
            },
        )))
        .unwrap();
        let mut frame = page(400, 250, [240, 240, 240]);
        for y in 115..135 {
            for x in 90..110 {
                let offset = ((y * 400 + x) * 4) as usize;
                frame.pixels[offset..offset + 3].copy_from_slice(&[20, 30, 40]);
            }
        }
        let original = frame.pixels.clone();
        let crop_rect = frame.rect;
        // The rotated source occupies every observed pixel. Its apparent
        // rectification margin is off-image replication, not usable background.
        let quad = PhysicalQuad {
            points: [(400, 0), (400, 250), (0, 250), (0, 0)].map(|(x, y)| PhysicalPoint { x, y }),
        };
        let request_id = RequestId::new();
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            capture_id: request_id,
            revision: 1,
            crop: Some(Arc::new(frame)),
            crop_rect,
            blocks: vec![crate::screen_result::ScreenResultBlockSnapshot {
                block_id: ScreenBlockId::from("no-background"),
                ocr_readings_disagree: false,
                source: "Y".into(),
                translation: "X".into(),
                completion: BlockCompletion::Completed,
                failure_message: None,
                bounds: crop_rect,
                fragments: vec![crop_rect],
                quad: Some(quad),
                fragment_quads: vec![quad],
                confidence_milli: 980,
            }],
            context: SourceContext::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.set_screen_view_mode(3);
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        let row = window.get_screen_blocks().row_data(0).unwrap();
        assert!(row.placed && row.callout && !row.failed && !row.not_placeable);
        assert_eq!(row.angle, 90.0);
        assert_eq!(row.plate.alpha(), 255);
        assert_eq!(window.get_screen_failed_blocks(), 0);
        assert_eq!(snapshot.crop.as_ref().unwrap().pixels, original);
        for image in [
            window.get_screen_crop_image(),
            window.get_screen_repaired_image(),
        ] {
            assert_eq!(image.to_rgba8().unwrap().as_bytes(), original.as_slice());
        }
        assert!(window.get_screen_use_repaired_image());

        window.show().unwrap();
        window.window().set_size(LogicalSize::new(
            window.get_screen_content_width(),
            window.get_screen_content_height() + 38.0,
        ));
        let sample = |image: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            // Inside the source marker, far from the rotated single glyph.
            let offset = ((125 + 38) * image.width() as usize + 100) * 4;
            image.as_bytes()[offset..offset + 4].to_vec()
        };
        let rendered = window.window().take_snapshot().unwrap();
        assert_eq!(
            sample(&rendered),
            [row.plate.red(), row.plate.green(), row.plate.blue(), 255],
            "the actual translated label must cover retained source ink opaquely"
        );
        assert_ne!(sample(&rendered), [20, 30, 40, 255]);

        window.set_screen_view_mode(1);
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        assert!(!window.get_screen_use_repaired_image());
        let original_view = window.window().take_snapshot().unwrap();
        assert_eq!(sample(&original_view), [20, 30, 40, 255]);
    }

    fn page(width: u32, height: u32, background: [u8; 3]) -> RgbaFrame {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            pixels.extend_from_slice(&[background[0], background[1], background[2], 255]);
        }
        RgbaFrame::try_new(
            rust_protocol::PhysicalRect {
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

    #[test]
    fn a_label_on_a_light_page_takes_the_page_colour_and_dark_ink() {
        let mut frame = page(120, 60, [250, 250, 248]);
        // Dark glyphs inside the row must not colour the plate.
        for y in 20..30 {
            for x in 30..60 {
                let offset = (y * frame.stride + x * 4) as usize;
                frame.pixels[offset..offset + 3].copy_from_slice(&[20, 20, 20]);
            }
        }

        let plate = super::surrounding_color(&frame, (30.0, 20.0, 30.0, 10.0), (1.0, 1.0)).unwrap();

        assert_eq!(plate, [250, 250, 248]);
        assert_eq!(super::ink_for(plate), super::DARK_INK);
    }

    #[test]
    fn a_label_on_a_dark_interface_keeps_the_light_ink() {
        let frame = page(120, 60, [17, 20, 26]);
        let plate = super::surrounding_color(&frame, (10.0, 10.0, 40.0, 12.0), (1.0, 1.0)).unwrap();

        assert_eq!(plate, [17, 20, 26]);
        assert_eq!(super::ink_for(plate), super::LIGHT_INK);
    }

    #[test]
    fn a_label_outside_the_picture_has_no_sampled_colour() {
        // A callout placed below the image: the design plate applies.
        let frame = page(120, 60, [250, 250, 248]);
        assert_eq!(
            super::surrounding_color(&frame, (0.0, 90.0, 100.0, 20.0), (1.0, 1.0)),
            None
        );
    }

    #[test]
    fn an_expired_result_says_copied_once_the_copy_is_confirmed() {
        use i_slint_backend_testing::ElementHandle;
        use slint::ComponentHandle;

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.set_screen_image_expired(true);
        window.show().unwrap();
        assert!(
            ElementHandle::find_by_accessible_label(&window, "COPY TEXT")
                .next()
                .is_some()
        );

        // What the desktop does when the input host answers TextCopied.
        window.set_screen_copied(true);

        assert!(
            ElementHandle::find_by_accessible_label(&window, "COPIED")
                .next()
                .is_some(),
            "the production window must show the confirmation"
        );
    }

    #[test]
    fn action_feedback_is_visible_without_discarding_the_translation_status() {
        use i_slint_backend_testing::ElementHandle;
        use slint::{ComponentHandle, Image, LogicalSize, Rgba8Pixel, SharedPixelBuffer};

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(500.0, 420.0));
        window.set_screen_crop_image(Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(
            32, 32,
        )));
        let find = |label| ElementHandle::find_by_accessible_label(&window, label).next();
        let visible = |label| find(label).is_some();
        let file_failure = "Could not save the PNG. Check the destination and try again.";
        let saved = "Original PNG saved.";
        let progress = "Translating…";
        for mode in [2, 3] {
            window.set_screen_view_mode(mode);
            window.set_screen_translating(true);
            window.set_screen_saving_file(true);
            crate::set_screen_action_notice(&window, "Saving the original PNG…");
            assert!(visible(progress), "{mode}");
            assert_eq!(find("Save file").unwrap().accessible_enabled(), Some(false));

            window.set_screen_saving_file(false);
            crate::set_screen_file_save_failure(&window, file_failure);
            assert!(visible(file_failure), "{mode}");
            assert!(window.get_screen_translating());
            assert_eq!(find("Save file").unwrap().accessible_enabled(), Some(true));
            assert_eq!(
                find("Retry translation").unwrap().accessible_enabled(),
                Some(false)
            );

            crate::set_screen_action_notice(&window, saved);
            assert!(visible(progress), "{mode}");
            assert!(!visible(saved));
            window.set_screen_translating(false);
            assert!(visible(saved), "{mode}");
            crate::set_screen_action_notice(&window, "");
        }

        crate::set_screen_file_save_failure(&window, file_failure);
        assert_eq!(window.get_screen_notice_height(), 52.0);
        assert!(visible(file_failure));
        assert!(!visible("Retry translation"));

        window.set_screen_translation_notice("Translation provider failed".into());
        let edit_failure = "Retry translation to determine the languages before editing.";
        crate::set_screen_action_notice(&window, edit_failure);
        assert!(visible(edit_failure));
        assert!(visible("Retry translation"));
        assert!(!visible(file_failure));

        crate::set_screen_action_notice(&window, "");
        assert!(visible("Translation provider failed"));
        assert_eq!(window.get_screen_notice_height(), 52.0);
    }

    #[test]
    fn selected_failed_row_reason_does_not_use_an_initial_or_untrusted_diagnostic() {
        for (diagnostic, expected) in [
            ("operation_deadline", "operation_deadline"),
            ("protected_values_changed", "protected_values_changed"),
            (
                "translation validation failed (protected_values_changed)",
                "protected_values_changed",
            ),
            ("empty_response", "empty_response"),
            (
                "translation validation failed after 2 retries (initial=protected_values_changed; retry=invalid_json_schema)",
                "",
            ),
            (
                "translation validation failed after 2 retries (initial=private provider reply; retry=protected_values_changed)",
                "",
            ),
            (
                "translation validation failed after 2 retries (initial=block_count_mismatch; retry=protected_values_changed private)",
                "",
            ),
            ("screen translation interrupted (backend_failure)", ""),
            (
                "screen translation interrupted (operation_deadline private)",
                "",
            ),
        ] {
            assert_eq!(super::screen_block_failure_code(Some(diagnostic)), expected);
        }
    }

    #[test]
    fn selected_failed_row_shows_its_safe_reason_and_preserves_retry_while_translating() {
        use i_slint_backend_testing::ElementHandle;
        use rust_protocol::{BlockCompletion, RequestId, SourceContext};
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize, Model,
            platform::{PointerEventButton, WindowEvent},
        };
        use std::{cell::Cell, rc::Rc, sync::Arc};
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let crop_rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 480,
            height: 310,
        };
        let crop = RgbaFrame::try_new(crop_rect, 480 * 4, vec![40; 480 * 310 * 4]).unwrap();
        let request_id = RequestId::new();
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            capture_id: request_id,
            revision: 1,
            crop: Some(Arc::new(crop)),
            crop_rect,
            blocks: [
                (
                    "title",
                    "Tier 4 Artifact",
                    "Артефакт 4 уровня",
                    BlockCompletion::Completed,
                    None,
                ),
                (
                    "cooldown",
                    "30",
                    "",
                    BlockCompletion::Failed,
                    Some(
                        "translation validation failed after 2 retries (initial=block_count_mismatch; retry=protected_values_changed)",
                    ),
                ),
                (
                    "duration",
                    "8 s",
                    "",
                    BlockCompletion::Failed,
                    Some("screen translation interrupted (operation_deadline)"),
                ),
                (
                    "other",
                    "Reload",
                    "",
                    BlockCompletion::Failed,
                    Some("private provider reply: protected_values_changed"),
                ),
                (
                    "empty",
                    "Armor",
                    "",
                    BlockCompletion::Failed,
                    Some("empty_response"),
                ),
            ]
            .into_iter()
            .enumerate()
            .map(|(i, (id, source, translation, completion, reason))| {
                crate::screen_result::ScreenResultBlockSnapshot {
                    ocr_readings_disagree: false,
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from(id),
                    source: source.into(),
                    translation: translation.into(),
                    completion,
                    failure_message: reason.map(str::to_owned),
                    bounds: PhysicalRect {
                        x: 20,
                        y: 25 + i as i32 * 60,
                        width: 200,
                        height: 30,
                    },
                    fragments: vec![],
                    confidence_milli: 990,
                }
            })
            .collect(),
            context: SourceContext::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        super::apply_snapshot(&window, &snapshot, None).unwrap();
        assert_eq!(window.get_screen_failed_blocks(), 4);
        let rows = window.get_screen_blocks();
        assert!(rows.row_data(0).unwrap().placed);
        assert!(rows.row_data(1).unwrap().failed && rows.row_data(1).unwrap().not_placeable);
        assert_eq!(
            rows.row_data(1).unwrap().failure_code.as_str(),
            "protected_values_changed"
        );
        assert_eq!(
            rows.row_data(2).unwrap().failure_code.as_str(),
            "operation_deadline"
        );
        assert!(rows.row_data(3).unwrap().failure_code.is_empty());
        let count = Rc::new(Cell::new(0));
        let clicks = count.clone();
        window.on_screen_translation_retry_requested(move || clicks.set(clicks.get() + 1));
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(600.0, 420.0));
        window.window().take_snapshot().unwrap();
        let visible = |label| {
            ElementHandle::find_by_accessible_label(&window, label)
                .next()
                .is_some()
        };
        let generic = "Some parts could not be translated. The original text is marked.";
        let changed = "The translation changed a protected value.";
        let timed_out = "This block could not be translated in time.";
        let empty_response = "The translator returned no text for this block.";
        for (index, expected) in [
            (-1, generic),
            (1, changed),
            (2, timed_out),
            (3, generic),
            (4, empty_response),
            (0, generic),
        ] {
            window.set_screen_selected_block(index);
            assert!(visible(expected), "{index}: {expected}");
            assert_eq!(window.get_screen_notice_height(), 52.0);
        }
        slint::select_bundled_translation("ru").unwrap();
        window.set_screen_selected_block(4);
        assert!(visible("Переводчик вернул пустой ответ для этого блока."));
        slint::select_bundled_translation("en").unwrap();
        window.set_screen_selected_block(-1);
        window.set_screen_translation_notice("Request failed".into());
        assert!(visible("Request failed"));
        window.set_screen_selected_block(2);
        assert!(visible(timed_out));
        window.set_screen_action_notice("Save failed".into());
        assert!(visible("Save failed"));
        window.set_screen_action_notice("".into());
        window.set_screen_translation_notice("".into());
        assert!(visible(timed_out));
        let click = || {
            let retry =
                ElementHandle::find_by_element_id(&window, "ScreenImageResult::retry-translation")
                    .next()
                    .unwrap();
            let origin = retry.absolute_position();
            let size = retry.size();
            let position =
                LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height / 2.0);
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
        };
        click();
        assert_eq!(
            count.get(),
            1,
            "visible retry button dispatches one request"
        );
        window.set_screen_translating(true);
        assert!(visible("Translating…"));
        assert!(!visible(timed_out));
        assert_eq!(window.get_screen_notice_height(), 52.0);
        click();
        assert_eq!(
            count.get(),
            1,
            "processing must not dispatch a duplicate retry"
        );
        window.set_screen_translating(false);
        assert!(visible(timed_out));
        window.set_screen_translation_retry_enabled(false);
        click();
        assert_eq!(
            count.get(),
            1,
            "restored results cannot overwrite lost edit provenance"
        );
    }

    #[test]
    fn double_clicking_another_row_leaves_the_editor_draft_for_the_host_to_confirm() {
        use rust_protocol::{
            BlockCompletion, RequestId, ScreenTextBlock, SourceContext, TranslatedScreenBlock,
        };
        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize, Model,
            platform::{PointerEventButton, WindowEvent},
        };
        use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

        i_slint_backend_testing::init_no_event_loop();
        let crop_rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 520,
            height: 450,
        };
        let request = RequestId::new();
        let frame =
            Arc::new(RgbaFrame::try_new(crop_rect, 520 * 4, vec![255; 520 * 450 * 4]).unwrap());
        let blocks = [("alpha", "Alpha", 50), ("bravo", "Bravo", 345)].map(|(id, text, y)| {
            ScreenTextBlock {
                ocr_readings_disagree: false,
                block_id: ScreenBlockId::from(id),
                source_text: text.into(),
                bounds: PhysicalRect {
                    x: 40,
                    y,
                    width: 120,
                    height: 24,
                },
                quad: None,
                fragments: Vec::new(),
                fragment_quads: Vec::new(),
                confidence_milli: 980,
            }
        });
        let mut document = crate::screen_result::ScreenTranslationDocument::new(
            request,
            frame,
            blocks.to_vec(),
            SourceContext::default(),
            1,
            1000,
        )
        .unwrap();
        document
            .apply_machine_blocks(
                request,
                0,
                [("alpha", "Альфа"), ("bravo", "Браво")]
                    .map(|(id, text)| TranslatedScreenBlock {
                        block_id: ScreenBlockId::from(id),
                        translated_text: text.into(),
                        completion: BlockCompletion::Completed,
                        failure_message: None,
                    })
                    .to_vec(),
            )
            .unwrap();

        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(520.0, 488.0));
        window.set_screen_selected_block(0);
        window.set_screen_editor_visible(true);
        window.set_screen_editor_translation("Черновик Альфы".into());
        super::apply_snapshot(&window, &document.result_snapshot().unwrap(), None).unwrap();
        assert_eq!(window.get_screen_selected_block(), 0);
        assert!(window.get_screen_editor_visible());

        let requested = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&requested);
        window.on_screen_block_edit_requested(move |index| log.borrow_mut().push(index));
        let row = window.get_screen_blocks().row_data(1).unwrap();
        assert!(row.placed);
        let position =
            LogicalPosition::new(row.x + row.width / 2.0, 38.0 + row.y + row.height / 2.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        let click = || {
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position,
                    button: PointerEventButton::Left,
                });
            assert_eq!(window.get_screen_selected_block(), 0);
            assert!(window.get_screen_editor_visible());
            assert_eq!(
                window.get_screen_editor_translation().as_str(),
                "Черновик Альфы"
            );
        };

        click();
        assert_eq!(requested.borrow().as_slice(), [1]);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
        click();
        // Both single-click callbacks and the double-click callback ask the
        // host to select another row. Slint leaves the draft untouched.
        assert_eq!(requested.borrow().as_slice(), [1, 1, 1]);
    }

    #[test]
    fn image_save_separates_the_original_from_translated_pixels() {
        use i_slint_backend_testing::ElementHandle;
        use slint::{
            ComponentHandle, Image, LogicalSize, Rgba8Pixel, SharedPixelBuffer, SharedString,
        };
        use std::{cell::RefCell, rc::Rc};

        i_slint_backend_testing::init_no_event_loop();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        slint::select_bundled_translation("en").unwrap();
        window.set_screen_crop_image(Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(
            16, 16,
        )));
        let actions = Rc::new(RefCell::new(Vec::<SharedString>::new()));
        let saved = Rc::clone(&actions);
        window.on_screen_save_file_requested(move |kind| saved.borrow_mut().push(kind));
        let deleted = Rc::clone(&actions);
        window.on_screen_delete_image_requested(move || deleted.borrow_mut().push("delete".into()));
        window.set_screen_translating(true);
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(380.0, 420.0));
        let find = |label: &str| {
            ElementHandle::find_by_accessible_label(&window, label)
                .next()
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        let menu = find("Save file");
        let delete = find("Delete image");
        assert_eq!(delete.accessible_enabled(), Some(false));
        menu.invoke_accessible_default_action();
        assert_eq!(
            find("Save translated image").accessible_enabled(),
            Some(false)
        );
        find("Save translated image").invoke_accessible_default_action();
        assert!(actions.borrow().is_empty());
        find("Save original image").invoke_accessible_default_action();
        assert_eq!(
            actions.borrow().as_slice(),
            &[SharedString::from("original")]
        );

        window.set_screen_translating(false);
        window.set_screen_can_save_translated(true);
        menu.invoke_accessible_default_action();
        find("Save translated image").invoke_accessible_default_action();
        delete.invoke_accessible_default_action();
        assert_eq!(
            actions
                .borrow()
                .iter()
                .map(SharedString::as_str)
                .collect::<Vec<_>>(),
            ["original", "translated", "delete"]
        );
        window.set_screen_image_expired(true);
        assert_eq!(menu.accessible_enabled(), Some(false));
    }

    #[test]
    fn screen_result_southeast_corner_requests_resize() {
        use std::{cell::Cell, rc::Rc};

        use slint::{
            ComponentHandle, LogicalPosition, LogicalSize,
            platform::{PointerEventButton, WindowEvent},
        };

        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some("software".into()),
            },
        )))
        .unwrap();
        let window = crate::ScreenTranslationWindow::new().unwrap();
        let requested = Rc::new(Cell::new(false));
        let requested_on_resize = Rc::clone(&requested);
        window.on_begin_resize(move || requested_on_resize.set(true));
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(400.0, 300.0));
        let position = LogicalPosition::new(395.0, 295.0);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        assert!(
            requested.get(),
            "the visible corner should initiate a resize"
        );
    }

    #[test]
    fn block_geometry_scales_and_long_text_grows_within_the_image() {
        let blocks = vec![
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("short"),
                source: "Menu".to_owned(),
                translation: "Меню".to_owned(),
                bounds: local_rect(100, 50, 200, 80),
                fragments: vec![local_rect(100, 50, 200, 80)],
                complete: true,
                confidence_milli: 900,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("long"),
                source: "Long source".to_owned(),
                translation:
                    "Очень длинный перевод, который нельзя уменьшать до нечитаемого размера"
                        .to_owned(),
                bounds: local_rect(700, 400, 80, 24),
                fragments: vec![local_rect(700, 400, 80, 24)],
                complete: true,
                confidence_milli: 500,
            },
        ];

        let laid_out = layout_blocks(crop_size(1_000, 500), 500, 250, &blocks);
        assert_eq!((laid_out[0].x, laid_out[0].y), (50.0, 25.0));
        assert_eq!(
            (laid_out[0].source_width, laid_out[0].source_height),
            (100.0, 40.0)
        );
        // The label is as wide as its text, never a plate the width of the box.
        assert!(laid_out[0].width < 100.0 && laid_out[0].width > 8.0);
        assert!(laid_out[0].height >= MIN_FONT_SIZE);
        assert!(laid_out[1].placed && !laid_out[1].callout);
        assert!(laid_out[1].x + laid_out[1].width <= 500.0);
        assert!(laid_out[1].y + laid_out[1].height <= 250.0);
        assert!(laid_out[1].font_size >= MIN_FONT_SIZE);
        assert!(laid_out[1].low_confidence);
    }

    #[test]
    fn warning_preview_clips_crop_local_coordinates_to_retained_pixels() {
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: -500,
                y: 350,
                width: 20,
                height: 30,
            },
            80,
            vec![255; 20 * 30 * 4],
        )
        .unwrap();
        let source = PhysicalRect {
            x: -2,
            y: 22,
            width: 9,
            height: 12,
        };
        assert_eq!(
            super::source_preview_pixels(Some(&frame), source),
            (0, 22, 7, 8)
        );
        assert_eq!(super::source_preview_pixels(None, source), (0, 0, 0, 0));
    }

    #[test]
    fn crop_local_blocks_do_not_subtract_the_physical_screen_origin() {
        let blocks = vec![
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("first"),
                source: "Focused source contracts: 61 pass, 1 Windows symlink EPERM skip"
                    .to_owned(),
                translation: "Сфокусированные исходные контракты: 61 прошли, 1 Windows symlink EPERM пропуск. Восстановление продукта, копирование и проверка только для чтения."
                    .to_owned(),
                bounds: local_rect(30, 13, 240, 120),
                fragments: vec![local_rect(30, 13, 240, 120)],
                complete: true,
                confidence_milli: 900,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("second"),
                source: "revalidated exact v3 lineage and its installed tree".to_owned(),
                translation: "Перепроверено точное происхождение v3, установленное дерево и пакет времени выполнения. Старый и новый контент остаются отдельной обязательной проверкой."
                    .to_owned(),
                bounds: local_rect(30, 133, 251, 117),
                fragments: vec![local_rect(30, 133, 251, 117)],
                complete: true,
                confidence_milli: 900,
            },
        ];

        let laid_out = layout_blocks(crop_size(305, 255), 305, 255, &blocks);

        assert_eq!((laid_out[0].source_x, laid_out[0].source_y), (30.0, 13.0));
        assert_eq!((laid_out[1].source_x, laid_out[1].source_y), (30.0, 133.0));
        assert!(laid_out[0].source_y + laid_out[0].source_height <= laid_out[1].source_y);
        assert_eq!((laid_out[0].x, laid_out[0].y), (30.0, 13.0));
        assert_eq!((laid_out[1].x, laid_out[1].y), (30.0, 133.0));
    }

    #[test]
    fn result_viewport_respects_the_monitor_work_area() {
        let (width, height) = fitted_image_size(
            crop_size(305, 255),
            LogicalWorkArea {
                width: 1280.0,
                height: 720.0,
            },
            1.0,
        );

        assert!(width <= 1248.0);
        assert!(height <= 650.0);
        assert_eq!((width, height), (305.0, 255.0));
    }

    #[test]
    fn adjacent_long_translations_remain_near_their_source_without_covering_each_other() {
        let long =
            "A translated paragraph that needs readable text near its original place ".repeat(4);
        let blocks = vec![
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("first"),
                source: "first".to_owned(),
                translation: long.clone(),
                bounds: local_rect(20, 20, 70, 20),
                fragments: vec![local_rect(20, 20, 70, 20)],
                complete: true,
                confidence_milli: 900,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("second"),
                source: "second".to_owned(),
                translation: long,
                bounds: local_rect(20, 45, 70, 20),
                fragments: vec![local_rect(20, 45, 70, 20)],
                complete: true,
                confidence_milli: 900,
            },
        ];

        let laid_out = layout_blocks(crop_size(440, 320), 440, 320, &blocks);

        assert!(
            laid_out
                .iter()
                .all(|block| block.placed || block.not_placeable)
        );
        assert!(
            laid_out
                .iter()
                .filter(|block| block.placed)
                .all(|block| block.font_size >= MIN_FONT_SIZE)
        );
        assert!(!overlaps(&laid_out[0], &laid_out[1]));
        assert_eq!((laid_out[0].x, laid_out[0].y), (20.0, 20.0));
        assert_eq!(laid_out[1].x, 20.0);
        assert!((45.0..=55.0).contains(&laid_out[1].y));
        assert!(
            laid_out
                .iter()
                .all(|row| !row.callout && !row.not_placeable)
        );
    }

    #[test]
    fn overflow_preview_leaves_the_source_visible_when_the_first_grapheme_does_not_fit() {
        let translation = "A\u{0301} compact translated paragraph that needs several lines";
        let short = BlockLayoutInput {
            block_id: ScreenBlockId::from("short"),
            source: "ON".into(),
            translation: "ДА".into(),
            bounds: local_rect(0, 0, 32, 20),
            fragments: Vec::new(),
            quad: None,
            fragment_quads: Vec::new(),
            complete: true,
            confidence_milli: 999,
        };
        let long_id = ScreenBlockId::from("long");
        for (width, preview_fits) in [(16, false), (36, false), (68, true)] {
            let long = BlockLayoutInput {
                block_id: long_id.clone(),
                source: "A".into(),
                translation: translation.into(),
                bounds: local_rect(44, 0, width, 20),
                ..short.clone()
            };
            let plan = plan_screen_result_layout(
                crop_size(44 + width, 20),
                &[short.clone(), long],
                ResultViewMode::OnImage,
                LogicalWorkArea {
                    width: 300.0,
                    height: 200.0,
                },
                &normal_measurer(),
            );
            let [short_row, long_row] = plan.blocks.as_slice() else {
                panic!("expected one layout row per translation");
            };
            assert!(short_row.placed && !short_row.overflow && !short_row.dual_pair);
            assert_eq!(long_row.placed, preview_fits, "preview width = {width}");
            assert_eq!(long_row.replace_source, preview_fits);
            assert_eq!(long_row.not_placeable, !preview_fits);
            assert!(long_row.dual_pair);
            assert_eq!(long_row.display_translation, translation);
            assert_eq!(
                plan.masks.iter().any(|mask| mask.block_id == long_id),
                preview_fits
            );
        }
    }

    #[test]
    fn wrapped_label_accepts_measured_height_when_preferred_width_is_intrinsic() {
        struct IntrinsicWidth;
        impl ScreenTextMeasurer for IntrinsicWidth {
            fn measure(&self, text: &str, width: f32, _: f32, _: bool) -> LogicalTextSize {
                let natural_width: f32 = if text == "Ag" { 14.0 } else { 180.0 };
                LogicalTextSize {
                    width: natural_width,
                    height: (natural_width / width).ceil() * 16.0,
                }
            }
        }

        let placement = super::Placement {
            x: 20.0,
            top: 6.0,
            band_top: 6.0,
            band_height: 50.0,
            baseline: None,
            right: 116.0,
            growth_right: 116.0,
            bottom: 60.0,
            source_height: 50.0,
            stacked: false,
        };
        let rect = super::wrapped(
            "Longer translated words",
            &placement,
            (160.0, 100.0),
            MIN_FONT_SIZE,
            false,
            &IntrinsicWidth,
        );
        assert_eq!(rect, Some((20.0, 6.0, 96.0, 50.0)));
    }

    #[test]
    fn a_word_is_cut_in_two_only_when_no_size_keeps_it_whole() {
        // Every letter is 0.6 of the type size wide and lines break anywhere.
        struct EvenLetters;
        impl ScreenTextMeasurer for EvenLetters {
            fn measure(&self, text: &str, width: f32, size: f32, _: bool) -> LogicalTextSize {
                let letter = size * 0.6;
                let per_line = (width / letter).floor().max(1.0);
                let letters = text.chars().count() as f32;
                LogicalTextSize {
                    width: letter * letters.min(per_line),
                    height: (letters / per_line).ceil() * size,
                }
            }
        }
        let place = |text: &str, room: f32| {
            let placement = super::Placement {
                x: 20.0,
                top: 6.0,
                band_top: 6.0,
                band_height: 20.0,
                baseline: None,
                right: 20.0 + room + 8.0,
                growth_right: 20.0 + room + 8.0,
                bottom: 90.0,
                source_height: 20.0,
                stacked: false,
            };
            super::in_place_candidate(
                text,
                &placement,
                (300.0, 100.0),
                20.0,
                false,
                &EvenLetters,
                &|_| true,
            )
        };

        // Five letters: 60 px at the source's 20 px, 38 px at 12.8 px.
        let (rect, size, fitted) = place("Позже", 40.0);
        assert!(fitted && size < 14.0, "smaller, not cut: {size}");
        assert!(rect.unwrap().3 < 2.0 * size, "one line");
        // Two short words wrap at the source's own size instead.
        let (_, size, fitted) = place("Да нет", 45.0);
        assert!(fitted && size > 13.0, "{size}");
        // A word that no size keeps whole is still shown.
        assert!(place("Конфиденциальность", 40.0).2);
    }

    #[test]
    fn a_wider_label_checks_the_actual_band_and_neighbouring_ink() {
        let placement = super::Placement {
            x: 20.0,
            top: 6.0,
            band_top: 6.0,
            band_height: 32.0,
            baseline: None,
            right: 100.0,
            growth_right: 100.0,
            bottom: 32.0,
            source_height: 32.0,
            stacked: false,
        };
        let crop = rust_protocol::PhysicalRect {
            x: 0,
            y: 0,
            width: 180,
            height: 100,
        };
        let viewport = (180.0, 100.0);
        let measure = normal_measurer();
        let old = super::in_place_candidate(
            "Расширить строку",
            &placement,
            viewport,
            MIN_FONT_SIZE,
            false,
            &measure,
            &|_| true,
        );
        assert!(
            !old.2,
            "the usual placement should run out of width and height"
        );
        for (ink_y, expected) in [(32, true), (16, false)] {
            let mut pixels = vec![255u8; 180 * 100 * 4];
            let pixel = (ink_y * 180 + 109) * 4;
            pixels[pixel..pixel + 3].fill(30);
            let frame = super::RgbaFrame::try_new(crop, 180 * 4, pixels).unwrap();
            let result = super::placement_in_plain_space(
                "Расширить строку",
                &placement,
                viewport,
                false,
                &measure,
                true,
                &|_, (x, y, w, h)| {
                    super::is_plain_background(
                        &frame,
                        super::PixelRect {
                            left: x.floor() as i64,
                            top: y.floor() as i64,
                            right: (x + w).ceil() as i64,
                            bottom: (y + h).ceil() as i64,
                        },
                        [255; 3],
                    )
                },
            );
            assert_eq!(result.is_some(), expected);
        }
    }

    #[test]
    fn a_wrapped_paragraph_may_reuse_only_source_ink_between_fixed_neighbours() {
        struct TwoLines;
        impl ScreenTextMeasurer for TwoLines {
            fn measure(&self, text: &str, width: f32, _: f32, _: bool) -> LogicalTextSize {
                let natural: f32 = if text == "Ag" { 16.0 } else { 250.0 };
                LogicalTextSize {
                    width: natural,
                    height: (natural / width).ceil() * 16.0,
                }
            }
        }
        let blocks: Vec<_> = [(9, 23), (28, 39), (62, 23)]
            .into_iter()
            .enumerate()
            .map(|(i, (y, h))| BlockLayoutInput {
                block_id: ScreenBlockId::from(format!("row-{i}")),
                source: "old".into(),
                translation: "translated paragraph".into(),
                bounds: local_rect(10, y, 140, h),
                fragments: if i == 1 {
                    vec![local_rect(10, 28, 140, 20), local_rect(10, 44, 140, 23)]
                } else {
                    vec![]
                },
                quad: None,
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 999,
            })
            .collect();
        let base = plan_screen_result_layout(
            crop_size(200, 100),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 500.0,
                height: 400.0,
            },
            &TwoLines,
        );
        let placement = super::Placement {
            x: 10.0,
            top: 28.0,
            band_top: 30.0,
            band_height: 24.0,
            baseline: Some(44.0),
            right: 180.0,
            growth_right: 180.0,
            bottom: 62.0,
            source_height: 39.0,
            stacked: false,
        };
        for (baseline, right, next_placed, foreign_pixel, expect) in [
            (44.0, 180.0, true, None, true),
            (47.0, 180.0, true, None, true),
            (53.0, 180.0, true, None, false),
            (44.0, 180.0, false, None, false),
            (44.0, 180.0, true, Some((160, 63)), false),
            (47.0, 132.0, true, None, true),
            (47.0, 132.0, true, Some((160, 45)), false),
        ] {
            let mut plan = base.clone();
            for (i, y, placed) in [(0, 10.0, true), (2, 66.0, next_placed)] {
                let row = &mut plan.blocks[i];
                row.placed = placed;
                row.replace_source = placed;
                row.y = y;
                row.height = 18.0;
                row.width = 100.0;
            }
            plan.blocks[1].source_background = Some([255; 3]);
            let mut pixels = vec![255; 200 * 100 * 4];
            for (x, y) in [(40, 63), foreign_pixel.unwrap_or((50, 63))] {
                let offset = (y * 200 + x) * 4;
                pixels[offset..offset + 3].fill(30);
            }
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 100,
                },
                800,
                pixels,
            )
            .unwrap();
            super::retry_between_fixed_rows(
                &mut plan,
                (
                    1,
                    super::Placement {
                        baseline: Some(baseline),
                        right,
                        ..placement
                    },
                    None,
                ),
                &frame,
                (1.0, 1.0),
                &TwoLines,
                true,
            );
            assert_eq!(plan.blocks[1].placed, expect);
            if baseline == 47.0 && expect {
                assert!((plan.blocks[1].y - 32.5).abs() < 0.001);
            }
            assert_eq!(plan.blocks[0].y, 10.0);
            assert_eq!(plan.blocks[2].y, 66.0);
        }
    }

    #[test]
    fn adjacent_missing_rows_are_placed_together_only_over_verified_ink() {
        let blocks: Vec<_> = [(10, 26), (28, 40), (62, 42), (100, 23)]
            .into_iter()
            .enumerate()
            .map(|(index, (y, height))| BlockLayoutInput {
                block_id: ScreenBlockId::from(format!("pair-{index}")),
                source: "old text".into(),
                translation: "word ".repeat(9),
                bounds: local_rect(10, y, if index == 0 { 165 } else { 120 }, height),
                fragments: if (1..=2).contains(&index) {
                    vec![local_rect(10, y, 120, 21), local_rect(10, y + 17, 120, 23)]
                } else {
                    vec![]
                },
                quad: None,
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 999,
            })
            .collect();
        let mut base = plan_screen_result_layout(
            crop_size(200, 130),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 500.0,
                height: 400.0,
            },
            &normal_measurer(),
        );
        for (index, top) in [(0, 10.0), (3, 100.0)] {
            let row = &mut base.blocks[index];
            (row.x, row.y, row.width, row.height) = (10.0, top, 150.0, 18.0);
            row.placed = true;
            row.replace_source = true;
            let (x, y, width, height) = base.source_fragments[index][0];
            base.masks.push(super::MaskLayout {
                block_id: row.block_id.clone(),
                x,
                y,
                width,
                height,
            });
        }
        let placement = |top, baseline| super::Placement {
            x: 10.0,
            top,
            band_top: top,
            band_height: 20.0,
            baseline: Some(baseline),
            right: 190.0,
            growth_right: 190.0,
            bottom: top + 32.0,
            source_height: 40.0,
            stacked: false,
        };
        for (preview, foreign_ink, expected) in [
            (false, false, true),
            (false, true, false),
            (true, false, true),
            (true, true, false),
        ] {
            let mut plan = base.clone();
            for row in &mut plan.blocks[1..3] {
                row.source_background = Some([255; 3]);
            }
            if preview {
                let row = &mut plan.blocks[2];
                row.placed = true;
                row.replace_source = true;
                row.overflow = true;
                let (x, y, width, height) = plan.source_fragments[2][0];
                plan.masks.push(super::MaskLayout {
                    block_id: row.block_id.clone(),
                    x,
                    y,
                    width,
                    height,
                });
            }
            let mut ink = vec![(165, 33), (40, 35), (40, 71)];
            if foreign_ink {
                ink.push((165, 50));
            }
            let mut pixels = vec![255; 200 * 130 * 4];
            for (x, y) in ink {
                let offset = (y * 200 + x) * 4;
                pixels[offset..offset + 3].fill(30);
            }
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 130,
                },
                800,
                pixels,
            )
            .unwrap();
            super::retry_adjacent_rows(
                &mut plan,
                &[
                    (1, placement(28.0, 45.0), None),
                    (2, placement(62.0, 79.0), None),
                ],
                &frame,
                (1.0, 1.0),
                &normal_measurer(),
                false,
            );
            assert_eq!(plan.blocks[1].placed, expected);
            assert_eq!(plan.blocks[2].placed, expected || preview);
            assert_eq!(plan.blocks[2].overflow, preview && !expected);
            assert_eq!(
                plan.masks.len(),
                if expected {
                    6
                } else {
                    2 + usize::from(preview)
                }
            );
            assert_eq!(plan.blocks[0].y, 10.0);
            assert_eq!(plan.blocks[3].y, 100.0);
        }
    }

    #[test]
    fn four_adjacent_rows_share_space_without_moving_existing_labels() {
        let blocks: Vec<_> = [(10, 26), (28, 40), (62, 42), (94, 40), (126, 42), (166, 23)]
            .into_iter()
            .enumerate()
            .map(|(index, (y, height))| BlockLayoutInput {
                block_id: ScreenBlockId::from(format!("run-{index}")),
                source: "old text".into(),
                translation: match index {
                    1 => "word ".repeat(13),
                    2 => "short label".into(),
                    _ => "word ".repeat(9),
                },
                bounds: local_rect(10, y, 120, height),
                fragments: if (1..=4).contains(&index) {
                    vec![
                        local_rect(10, y, 120, 21),
                        local_rect(10, y + 17, 120, height - 17),
                    ]
                } else {
                    vec![]
                },
                quad: None,
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 999,
            })
            .collect();
        let mut plan = plan_screen_result_layout(
            crop_size(200, 190),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 500.0,
                height: 400.0,
            },
            &normal_measurer(),
        );
        for (index, y) in [(0, 10.0), (5, 166.0)] {
            let row = &mut plan.blocks[index];
            (row.x, row.y, row.width, row.height) = (10.0, y, 120.0, 18.0);
            row.placed = true;
            row.replace_source = true;
        }
        for row in &mut plan.blocks[1..5] {
            row.source_background = Some([255; 3]);
        }
        plan.blocks[1].source_background = Some([242; 3]);
        let placements = [28.0, 62.0, 94.0, 126.0].map(|top| super::Placement {
            x: 10.0,
            top,
            band_top: top,
            band_height: 20.0,
            baseline: Some(top + 16.0),
            right: 190.0,
            growth_right: 190.0,
            bottom: top + 32.0,
            source_height: 40.0,
            stacked: false,
        });
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 200,
                height: 190,
            },
            800,
            vec![255; 200 * 190 * 4],
        )
        .unwrap();
        let members = [
            (1, placements[0], None),
            (2, placements[1], None),
            (3, placements[2], None),
            (4, placements[3], None),
        ];
        super::retry_adjacent_rows(
            &mut plan,
            &members,
            &frame,
            (1.0, 1.0),
            &normal_measurer(),
            false,
        );
        assert!(
            plan.blocks[1..5]
                .iter()
                .all(|row| row.placed && !row.overflow)
        );
        assert!(plan.blocks[1].height > 40.0);
        assert!(plan.blocks[2].y > placements[1].top + 8.0);
        assert_eq!(plan.blocks[0].y, 10.0);
        assert_eq!(plan.blocks[5].y, 166.0);
        assert_eq!(plan.masks.len(), 8);
    }

    #[test]
    fn a_dense_numbered_item_keeps_its_indent_when_two_lines_fit() {
        struct KeyboardItem;
        impl ScreenTextMeasurer for KeyboardItem {
            fn measure(&self, text: &str, width: f32, _: f32, _: bool) -> LogicalTextSize {
                let natural: f32 = if text == "Ag" { 16.0 } else { 1140.0 };
                LogicalTextSize {
                    width: natural,
                    height: (natural / width).ceil() * 16.0,
                }
            }
        }
        const TRANSLATED: &str = concat!(
            "3. Яркое RGB-освещение: погрузитесь в спектр цветов с запрограммированной ",
            "макроклавиатурой, которая предлагает настраиваемую подсветку RGB ",
            "для привлекательной и атмосферной настройки.",
        );
        let block =
            |id: &str, source: &str, translation: &str, bounds, fragments| BlockLayoutInput {
                block_id: ScreenBlockId::from(id.to_owned()),
                source: source.into(),
                translation: translation.into(),
                bounds,
                fragments,
                quad: None,
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 999,
            };
        let blocks = [
            block(
                "item-2",
                "2. Three layers with LED indicators",
                "2. Три уровня со светодиодными индикаторами",
                local_rect(32, 105, 1024, 53),
                vec![
                    local_rect(32, 105, 1024, 23),
                    local_rect(33, 122, 985, 21),
                    local_rect(34, 139, 166, 18),
                ],
            ),
            block(
                "item-3",
                "3. Vibrant RGB lighting: Immerse yourself in a spectrum of colors with a programmed macro keyboard that offers customizable RGB backlighting for an engaging and atmospheric setting.",
                TRANSLATED,
                local_rect(32, 152, 999, 43),
                vec![local_rect(32, 152, 999, 24), local_rect(32, 168, 415, 26)],
            ),
            block(
                "item-4",
                "4. Bluetooth compatible connection",
                "4. Совместимое подключение Bluetooth",
                local_rect(33, 186, 1017, 36),
                vec![local_rect(33, 186, 1017, 21), local_rect(33, 202, 831, 20)],
            ),
        ];
        let mut base = plan_screen_result_layout(
            crop_size(1169, 240),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 1800.0,
                height: 1100.0,
            },
            &KeyboardItem,
        );
        let fixed = [
            (0, (34.0, 106.402, 1135.0, 37.0)),
            (2, (34.0, 187.5, 1135.0, 34.0)),
        ];
        for (index, rect) in fixed {
            let row = &mut base.blocks[index];
            (row.x, row.y, row.width, row.height) = rect;
            row.placed = true;
            row.replace_source = true;
        }
        base.blocks[1].source_background = Some([255; 3]);

        let mut pixels = vec![255; 1169 * 240 * 4];
        for (x, y) in [(40, 161), (40, 178), (45, 187)] {
            let offset = (y * 1169 + x) * 4;
            pixels[offset..offset + 3].fill(30);
        }
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 1169,
                height: 240,
            },
            1169 * 4,
            pixels,
        )
        .unwrap();

        for (right, next_finishes_later, expected_x, expected_height, in_margin) in [
            (500.0, true, 21.0, 18.0, true),
            (1041.0, false, 34.0, 34.0, false),
            (1041.0, true, 34.0, 34.0, false),
        ] {
            let mut plan = base.clone();
            let placement = super::Placement {
                x: 34.0,
                top: 152.0,
                band_top: 150.0,
                band_height: 48.0,
                baseline: Some(170.0),
                right,
                growth_right: right,
                bottom: 186.0,
                source_height: 43.0,
                stacked: false,
            };
            let retry = |plan: &mut super::ScreenResultLayoutPlan, adjust| {
                super::retry_between_fixed_rows(
                    plan,
                    (1, placement, None),
                    &frame,
                    (1.0, 1.0),
                    &KeyboardItem,
                    adjust,
                );
            };
            if next_finishes_later {
                plan.blocks[2].placed = false;
                plan.blocks[2].replace_source = false;
            }
            retry(&mut plan, false);
            if next_finishes_later {
                assert!(plan.blocks[1].placed_in_margin);
                plan.blocks[2].placed = true;
                plan.blocks[2].replace_source = true;
                retry(&mut plan, true);
            }
            for (index, rect) in fixed {
                let row = &plan.blocks[index];
                assert_eq!((row.x, row.y, row.width, row.height), rect);
                assert_eq!(
                    row.display_translation,
                    base.blocks[index].display_translation
                );
                assert!(row.placed && row.replace_source);
            }
            let item = &plan.blocks[1];
            assert!(item.placed && item.replace_source && !item.overflow);
            assert_eq!(item.display_translation, TRANSLATED);
            let masks: Vec<_> = plan
                .masks
                .iter()
                .filter(|mask| mask.block_id == item.block_id)
                .map(|mask| (mask.x, mask.y, mask.width, mask.height))
                .collect();
            assert_eq!(masks, plan.source_fragments[1]);
            assert_eq!((item.x, item.height), (expected_x, expected_height));
            assert_eq!(item.placed_in_margin, in_margin);
        }
    }

    #[test]
    fn review_rows_wrap_around_the_retained_link_only_when_the_extra_line_is_clear() {
        let mut words = vec!["word"; 49];
        words.push("tail");
        let text = words.join(" ");
        let body = BlockLayoutInput {
            block_id: ScreenBlockId::from("body"),
            source: "visible review".into(),
            translation: text.clone(),
            bounds: local_rect(14, 94, 403, 67),
            fragments: vec![
                local_rect(14, 94, 393, 18),
                local_rect(14, 110, 403, 18),
                local_rect(15, 128, 398, 15),
                local_rect(14, 141, 330, 20),
            ],
            quad: None,
            fragment_quads: vec![],
            complete: true,
            confidence_milli: 999,
        };
        let link = BlockLayoutInput {
            block_id: ScreenBlockId::from("link"),
            source: "Читать ещё".into(),
            translation: "Читать ещё".into(),
            bounds: local_rect(344, 141, 83, 19),
            fragments: vec![],
            ..body.clone()
        };
        let plan = plan_screen_result_layout(
            crop_size(439, 222),
            &[body, link],
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 600.,
                height: 500.,
            },
            &normal_measurer(),
        );
        let placement = super::Placement {
            x: 13.,
            top: 94.,
            band_top: 98.,
            band_height: 60.,
            baseline: Some(108.),
            right: 417.,
            growth_right: 417.,
            bottom: 141.,
            source_height: 67.,
            stacked: false,
        };
        for busy in [false, true] {
            let mut plan = plan.clone();
            plan.blocks[0].source_background = Some([255; 3]);
            let pixels = (0..222)
                .flat_map(|y| {
                    (0..439).flat_map(move |x| {
                        if (350..425).contains(&x) && (145..158).contains(&y) {
                            [40, 120, 240, 255]
                        } else if busy && x == 20 && (164..171).contains(&y) {
                            [85, 85, 85, 255]
                        } else {
                            [255; 4]
                        }
                    })
                })
                .collect();
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 439,
                    height: 222,
                },
                439 * 4,
                pixels,
            )
            .unwrap();
            super::place_review_paragraph(
                &mut plan,
                0,
                placement,
                &frame,
                (1., 1.),
                &normal_measurer(),
            );
            let row = &plan.blocks[0];
            assert_eq!(row.placed, !busy);
            assert_eq!(row.display_translation, text);
            if busy {
                assert!(row.text_lines.is_empty() && plan.masks.is_empty());
                continue;
            }
            assert_eq!(row.text_lines.len(), 5);
            assert_eq!(
                row.text_lines
                    .iter()
                    .map(|(_, s)| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                text
            );
            assert!(
                row.text_lines
                    .iter()
                    .all(
                        |(r, _)| !super::rectangles_overlap(*r, (344., 141., 83., 19.))
                            && r.1 + r.3 <= 176.
                    )
            );
            assert_eq!(plan.masks.len(), 4);
        }
    }

    #[test]
    fn continuation_marks_the_visible_translation_without_discarding_its_last_token() {
        for (text, expected) in [
            ("before d", "before d…"),
            ("algo qi  ", "algo qi…"),
            ("mode I", "mode I…"),
            (r"save to C:\tmp\d", r"save to C:\tmp\d…"),
            ("already marked...", "already marked..."),
            ("already marked… ", "already marked… "),
            ("", ""),
        ] {
            assert_eq!(super::mark_source_continuation(text.into(), true), expected);
            assert_eq!(super::mark_source_continuation(text.into(), false), text);
        }
    }

    #[test]
    fn a_caption_keeps_a_contaminated_graphic_mask_out_of_the_image() {
        let kept = BlockLayoutInput {
            block_id: ScreenBlockId::from("unchanged-emblem-name"),
            source: "RGB".into(),
            translation: "RGB".into(),
            bounds: local_rect(50, 27, 70, 36),
            fragments: vec![],
            quad: None,
            fragment_quads: vec![],
            complete: true,
            confidence_milli: 999,
        };
        let label = BlockLayoutInput {
            block_id: ScreenBlockId::from("emblem-label"),
            source: "light".into(),
            translation: "Свет".into(),
            bounds: local_rect(45, 50, 85, 54),
            ..kept.clone()
        };
        let blocks = [kept, label];
        let work_area = LogicalWorkArea {
            width: 600.0,
            height: 500.0,
        };
        for (blocked, compound) in [(false, false), (true, false), (false, true)] {
            let mut blocks = blocks.clone();
            if !compound {
                blocks[0].source = "Mode".into();
                blocks[0].translation = "Mode".into();
            }
            let caption = !blocked && !compound;
            let pixels = (0..145)
                .flat_map(|y| {
                    (0..300).flat_map(move |x| {
                        if x == 46 && (46..72).contains(&y) {
                            [200, 40, 75, 255]
                        } else if (42..85).contains(&x) && (90..100).contains(&y) {
                            [125, 6, 234, 255]
                        } else if (42..134).contains(&x) && (46..108).contains(&y) {
                            [138 + ((x - 42) / 12) as u8, 181, 248, 255]
                        } else if blocked && (139..298).contains(&x) && y == 77 {
                            [85, 85, 85, 255]
                        } else {
                            [255; 4]
                        }
                    })
                })
                .collect();
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 300,
                    height: 145,
                },
                300 * 4,
                pixels,
            )
            .unwrap();
            let plan = plan_screen_result_layout_with_frame(
                crop_size(300, 145),
                &blocks,
                ResultViewMode::OnImage,
                work_area,
                &normal_measurer(),
                Some(&frame),
            );
            assert!(plan.masks.is_empty() && plan.oriented_masks.is_empty());
            assert!(!plan.blocks[1].replace_source);
            assert_eq!(plan.blocks[1].callout, caption);
            assert_eq!(plan.blocks[1].dual_pair, !caption);
            assert_eq!(plan.blocks[1].placed, caption);
            assert_eq!(plan.connectors.len(), usize::from(caption));
            if caption {
                assert!(plan.blocks[1].x >= 134.0);
            }
            let (repaired, _) = super::repaired_image(&frame, &plan, (1.0, 1.0));
            assert_eq!(
                repaired.to_rgba8().unwrap().as_bytes(),
                frame.pixels.as_slice()
            );
            let dual = plan_screen_result_layout_with_frame(
                crop_size(300, 145),
                &blocks,
                ResultViewMode::Dual,
                work_area,
                &normal_measurer(),
                Some(&frame),
            );
            assert!(dual.blocks[1].dual_pair);
            assert!(dual.masks.is_empty() && dual.oriented_masks.is_empty());
        }
    }

    #[test]
    fn grouped_caption_uses_one_bilingual_pair_without_erasing_the_emblem() {
        use rust_protocol::{PhysicalPoint, PhysicalQuad};

        let fragments = [local_rect(50, 27, 70, 36), local_rect(45, 50, 85, 54)];
        let fragment_quads = fragments
            .iter()
            .map(|fragment| {
                let bounds = fragment.to_ocr_bounds();
                let (x, y) = (bounds.x, bounds.y);
                let (right, bottom) = (x + bounds.width as i32, y + bounds.height as i32);
                PhysicalQuad {
                    points: [(x, y), (right, y), (right, bottom), (x, bottom)]
                        .map(|(x, y)| PhysicalPoint { x, y }),
                }
            })
            .collect();
        let grouped = BlockLayoutInput {
            block_id: ScreenBlockId::from("emblem"),
            source: "RGB light".into(),
            translation: "RGB-Beleuchtung".into(),
            bounds: local_rect(45, 27, 85, 77),
            fragments: fragments.to_vec(),
            quad: None,
            fragment_quads,
            complete: true,
            confidence_milli: 999,
        };
        for mode in [ResultViewMode::OnImage, ResultViewMode::Dual] {
            let plan = plan_screen_result_layout(
                crop_size(300, 145),
                std::slice::from_ref(&grouped),
                mode,
                LogicalWorkArea {
                    width: 600.0,
                    height: 500.0,
                },
                &normal_measurer(),
            );
            let [row] = plan.blocks.as_slice() else {
                panic!("expected exactly one bilingual pair");
            };
            assert!(row.dual_pair && !row.placed && !row.replace_source);
            assert_eq!(row.source, "RGB light");
            assert_eq!(row.display_translation, "RGB-Beleuchtung");
            assert!(plan.masks.is_empty() && plan.oriented_masks.is_empty());
            assert!(plan.connectors.is_empty());
        }
    }

    #[test]
    fn original_pixels_fit_a_high_dpi_monitor_without_enlarging() {
        let work_area = LogicalWorkArea {
            width: 1280.0,
            height: 720.0,
        };
        assert_eq!(
            fitted_image_size(crop_size(900, 600), work_area, 1.0),
            (900.0, 600.0)
        );
        assert_eq!(
            fitted_image_size(crop_size(900, 600), work_area, 1.0 / 1.5),
            (600.0, 400.0)
        );
        assert_eq!(
            fitted_image_size(crop_size(900, 600), work_area, 0.5),
            (450.0, 300.0)
        );
    }

    #[test]
    fn odd_capture_dimensions_reach_the_slint_canvas_at_native_scale() {
        use i_slint_backend_testing::ElementHandle;
        use rust_protocol::{RequestId, SourceContext};
        use slint::{ComponentHandle, LogicalSize, platform::WindowEvent};
        use std::sync::Arc;

        i_slint_backend_testing::init_no_event_loop();
        let crop_rect = PhysicalRect {
            x: 0,
            y: 0,
            width: 901,
            height: 601,
        };
        let stride = crop_rect.width * 4;
        let crop = RgbaFrame::try_new(
            crop_rect,
            stride,
            vec![255; (stride * crop_rect.height) as usize],
        )
        .unwrap();
        let request_id = RequestId::new();
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            capture_id: request_id,
            revision: 1,
            crop: Some(Arc::new(crop)),
            crop_rect,
            blocks: vec![],
            context: SourceContext::default(),
            created_unix_ms: 1,
            expires_unix_ms: u64::MAX,
        };
        let window = crate::ScreenTranslationWindow::new().unwrap();
        window.show().unwrap();
        for scale_factor in [1.5, 2.0] {
            window
                .window()
                .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            assert_eq!(window.window().scale_factor(), scale_factor);
            window.window().set_size(LogicalSize::new(700.0, 500.0));
            let display = (1280.0, 720.0, 1.0 / scale_factor);
            super::apply_snapshot_for_display(&window, &snapshot, display, display).unwrap();
            let canvas =
                ElementHandle::find_by_element_id(&window, "ScreenImageResult::image-content")
                    .next()
                    .unwrap()
                    .size();
            assert!((canvas.width * scale_factor - 901.0).abs() < 0.001);
            assert!((canvas.height * scale_factor - 601.0).abs() < 0.001);
            assert_eq!(window.get_screen_content_width(), canvas.width.ceil());
            assert_eq!(window.get_screen_content_height(), canvas.height.ceil());
        }
    }

    #[test]
    fn moving_a_result_keeps_image_and_source_hit_target_at_native_pixel_size() {
        let bounds = local_rect(450, 210, 90, 30);
        let blocks = [BlockLayoutInput {
            block_id: ScreenBlockId::from("heading"),
            source: "Heading".into(),
            translation: "Heading".into(),
            bounds,
            fragments: vec![bounds],
            quad: None,
            fragment_quads: vec![],
            complete: true,
            confidence_milli: 1000,
        }];
        let layout = |device_scale: f32| {
            super::plan_screen_result_layout_for_display(
                crop_size(900, 600),
                &blocks,
                ResultViewMode::Original,
                LogicalWorkArea {
                    width: 1280.0,
                    height: 720.0,
                },
                &normal_measurer(),
                None,
                1.0 / device_scale,
            )
        };
        for (device_scale, expected_width) in [(1.0, 900.0), (1.5, 600.0)] {
            let plan = layout(device_scale);
            let row = &plan.blocks[0];
            assert_eq!(plan.image_width, expected_width);
            assert!((plan.image_width * device_scale - 900.0).abs() < 0.1);
            assert!((row.source_x * device_scale - 450.0).abs() < 0.1);
            assert!((row.source_width * device_scale - 90.0).abs() < 0.1);
        }
    }

    #[test]
    fn tilted_caption_uses_only_a_nearby_clear_margin_and_retains_its_source() {
        let blocks = [
            ("upper", "Mode", "Mode", local_rect(30, 20, 48, 28)),
            ("caption", "light", "Свет", local_rect(28, 37, 52, 33)),
        ]
        .map(|(id, source, translation, bounds)| BlockLayoutInput {
            block_id: ScreenBlockId::from(id),
            source: source.into(),
            translation: translation.into(),
            bounds,
            quad: None,
            fragments: vec![],
            fragment_quads: vec![],
            complete: true,
            confidence_milli: 970,
        });
        let initial = plan_screen_result_layout(
            crop_size(200, 90),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 500.0,
                height: 400.0,
            },
            &normal_measurer(),
        );
        for (canvas_end, right_edge, obstructed, expected) in [
            (200, 94, false, true),
            (132, 94, false, false),
            (200, 120, false, false),
            (200, 94, true, false),
        ] {
            let mut plan = initial.clone();
            plan.image_width = canvas_end as f32;
            plan.blocks[1].not_placeable = true;
            if obstructed {
                plan.source_fragments[0].push((89.0, 52.0, 2.0, 4.0));
            }
            let data = (0..90)
                .flat_map(|y| {
                    (0..canvas_end).flat_map(move |x| {
                        if x < right_edge {
                            [30, (x + y) as u8, 170, 255]
                        } else {
                            [255; 4]
                        }
                    })
                })
                .collect();
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: canvas_end,
                    height: 90,
                },
                canvas_end * 4,
                data,
            )
            .unwrap();
            super::attach_preserving_caption(&mut plan, 1, &frame, (1.0, 1.0), &normal_measurer());
            assert_eq!(plan.blocks[1].callout, expected);
            assert_eq!(plan.blocks[1].placed, expected);
            assert!(!plan.blocks[1].replace_source);
            assert!(plan.masks.is_empty() && plan.oriented_masks.is_empty());
            assert_eq!(plan.connectors.len(), usize::from(expected));
            if expected {
                let line = &plan.connectors[0];
                assert!(line.start_x >= right_edge as f32 + 2.0 && line.end_x == plan.blocks[1].x);
                assert!(plan.blocks[1].x + plan.blocks[1].width <= canvas_end as f32);
                assert!(plan.blocks[1].source_x < line.start_x);
            }
        }
    }

    #[test]
    fn a_single_row_can_share_erased_padding_but_not_the_next_label_or_foreign_ink() {
        let blocks: Vec<_> = [(21, 23), (40, 21), (53, 25)]
            .into_iter()
            .enumerate()
            .map(|(i, (y, h))| BlockLayoutInput {
                block_id: ScreenBlockId::from(format!("r-{i}")),
                source: "word".into(),
                translation: "a longer translation".into(),
                bounds: local_rect(10, y, 70, h),
                fragments: vec![],
                quad: None,
                fragment_quads: vec![],
                complete: true,
                confidence_milli: 950,
            })
            .collect();
        let base = plan_screen_result_layout(
            crop_size(200, 100),
            &blocks,
            ResultViewMode::Original,
            LogicalWorkArea {
                width: 500.0,
                height: 400.0,
            },
            &normal_measurer(),
        );
        let placement = super::Placement {
            x: 10.0,
            top: 40.0,
            band_top: 40.0,
            band_height: 21.0,
            baseline: Some(56.0),
            right: 190.0,
            growth_right: 190.0,
            bottom: 53.0,
            source_height: 21.0,
            stacked: false,
        };
        for (previous_y, next_y, next_placed, foreign_pixel, right, right_ink, expect) in [
            (26.0, 56.0, true, false, 190.0, false, true),
            (28.5, 56.0, true, false, 190.0, false, true),
            (28.5, 56.0, true, false, 113.0, false, true),
            (28.5, 56.0, true, false, 113.0, true, false),
            (28.5, 56.0, true, true, 190.0, false, false),
            (26.0, 55.0, true, false, 190.0, false, false),
            (26.0, 56.0, false, false, 190.0, false, false),
            (26.0, 56.0, true, true, 190.0, false, false),
        ] {
            let mut plan = base.clone();
            for (index, top, placed) in [(0, previous_y, true), (2, next_y, next_placed)] {
                let row = &mut plan.blocks[index];
                row.placed = placed;
                row.replace_source = placed;
                row.y = top;
                row.height = 18.0;
            }
            plan.blocks[1].source_background = Some([255; 3]);
            let mut pixels = vec![255; 200 * 100 * 4];
            let x = if foreign_pixel { 105 } else { 40 };
            let offset = (54 * 200 + x) * 4;
            pixels[offset..offset + 3].fill(35);
            if right_ink {
                let offset = (46 * 200 + 120) * 4;
                pixels[offset..offset + 3].fill(35);
            }
            let frame = RgbaFrame::try_new(
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 100,
                },
                800,
                pixels,
            )
            .unwrap();
            super::retry_between_fixed_rows(
                &mut plan,
                (1, super::Placement { right, ..placement }, None),
                &frame,
                (1.0, 1.0),
                &normal_measurer(),
                true,
            );
            assert_eq!(plan.blocks[1].placed, expect);
            if previous_y == 28.5 && expect {
                assert!((plan.blocks[1].y - 42.0).abs() < 0.01);
            }
            assert_eq!(plan.blocks[0].y, previous_y);
            assert_eq!(plan.blocks[2].y, next_y);
        }
    }

    #[test]
    fn a_two_line_source_can_use_only_confirmed_margins_for_a_single_translation() {
        let placement = super::Placement {
            x: 15.0,
            top: 10.0,
            band_top: 10.0,
            band_height: 22.0,
            baseline: None,
            right: 100.0,
            growth_right: 100.0,
            bottom: 55.0,
            source_height: 38.0,
            stacked: false,
        };
        let try_margin = |ink_x: f32, clear: bool| {
            super::single_line_in_margins(
                "abcdefghijklmnopq",
                &placement,
                (130.0, 80.0),
                false,
                &normal_measurer(),
                &|_| clear,
                &|(x, _, width, _)| !(x <= ink_x && ink_x < x + width),
            )
        };
        let rect = try_margin(-1.0, true).unwrap();
        assert!(rect.0 < placement.x && (rect.0 + rect.2 - 130.0).abs() < 0.01);
        assert!(try_margin(12.0, true).is_none(), "keep the left foreground");
        assert!(
            try_margin(110.0, true).is_none(),
            "keep the right foreground"
        );
        assert!(
            try_margin(-1.0, false).is_none(),
            "keep the neighbouring label"
        );
    }

    #[test]
    fn wrapped_label_may_use_only_confirmed_space_below_its_old_limit() {
        let placement = super::Placement {
            x: 20.0,
            top: 6.0,
            band_top: 6.0,
            band_height: 30.0,
            baseline: None,
            right: 120.0,
            growth_right: 120.0,
            bottom: 37.0,
            source_height: 30.0,
            stacked: false,
        };
        let viewport = (180.0, 100.0);
        let measure = normal_measurer();
        let text = "Текст на две длинные строки";
        assert!(
            super::wrapped(text, &placement, viewport, MIN_FONT_SIZE, false, &measure).is_none()
        );
        let retry = |clear| {
            super::placement_in_plain_space(
                text,
                &placement,
                viewport,
                false,
                &measure,
                false,
                &|_, strip| clear && strip.1 == placement.bottom && strip.3 > 0.0 && strip.3 < 4.0,
            )
        };
        assert!(retry(true).is_some());
        assert!(retry(false).is_none());
    }

    #[test]
    fn long_label_cannot_cross_a_neighbour_or_move_to_the_other_column() {
        let long = "Длинный текст, который нельзя рисовать поверх соседних полей ".repeat(5);
        let inputs = [
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("right"),
                source: "Account".into(),
                translation: long.clone(),
                bounds: local_rect(265, 20, 68, 22),
                fragments: Vec::new(),
                complete: true,
                confidence_milli: 980,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("left"),
                source: "Status".into(),
                translation: "Status".into(),
                bounds: local_rect(30, 20, 80, 22),
                fragments: Vec::new(),
                complete: true,
                confidence_milli: 980,
            },
            BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("below"),
                source: "45".into(),
                translation: "45".into(),
                bounds: local_rect(266, 45, 65, 24),
                fragments: Vec::new(),
                complete: true,
                confidence_milli: 980,
            },
        ];
        for mode in [ResultViewMode::OnImage, ResultViewMode::Dual] {
            let plan = plan_screen_result_layout(
                crop_size(350, 160),
                &inputs,
                mode,
                LogicalWorkArea {
                    width: 382.0,
                    height: 230.0,
                },
                &normal_measurer(),
            );
            let row = &plan.blocks[0];
            assert_eq!(row.translation, long);
            if mode == ResultViewMode::Dual {
                assert!(row.dual_pair && !row.placed && !row.replace_source);
                assert!(row.source_x >= 264.0);
                assert!(!plan.masks.iter().any(|mask| mask.block_id == row.block_id));
                continue;
            }
            assert!(row.overflow);
            if row.placed {
                assert!(row.x >= 264.0);
                assert!(row.y + row.height <= 45.5);
            } else {
                assert!(row.not_placeable);
                assert!(!plan.masks.iter().any(|mask| mask.block_id == row.block_id));
            }
        }
    }

    #[test]
    fn dense_results_keep_every_complete_translation_within_the_image() {
        let long = "A translated paragraph that cannot fit inside its source rectangle ".repeat(5);
        let blocks = (0..8)
            .map(|index| BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from(format!("block-{index}")),
                source: format!("source {index}"),
                translation: long.clone(),
                bounds: local_rect(0, index * 40, 440, 36),
                fragments: vec![local_rect(0, index * 40, 440, 36)],
                complete: true,
                confidence_milli: 900,
            })
            .collect::<Vec<_>>();

        let laid_out = layout_blocks(crop_size(440, 320), 440, 320, &blocks);

        assert!(laid_out.iter().all(|block| block.placed));
        assert!(laid_out.iter().all(|row| !row.callout));
        assert!(laid_out.iter().all(|row| row.y + row.height <= 320.0));
        assert!(laid_out.iter().all(|row| row.translation == long));
    }

    #[test]
    fn dense_underlays_never_nudge_text_far_from_its_source() {
        let blocks = (0..10)
            .map(|index| BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from(format!("dense-{index}")),
                source: format!("source {index}"),
                translation: "A longer translation near the same source row".into(),
                bounds: local_rect(20, index * 12, 180, 11),
                fragments: vec![local_rect(20, index * 12, 180, 11)],
                complete: true,
                confidence_milli: 900,
            })
            .collect::<Vec<_>>();
        let rows = layout_blocks(crop_size(240, 220), 240, 220, &blocks);
        // The first nine lines have no room for readable text without
        // covering the next source. Keep their exact hit areas and overflow.
        for row in &rows[..9] {
            assert!(!row.placed && !row.replace_source && row.not_placeable);
            assert!(row.overflow && !row.translation.is_empty());
            assert_eq!((row.x, row.y), (row.source_x, row.source_y));
        }
        let last = &rows[9];
        assert!(last.placed && last.replace_source && !last.overflow);
        assert_eq!(last.x, last.source_x);
        assert!((last.y - last.source_y).abs() <= 10.0);
    }

    #[test]
    fn dense_results_never_create_an_external_translation_column() {
        let long = "A translated paragraph that cannot fit inside its source rectangle ".repeat(5);
        let blocks = (0..8)
            .map(|index| BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from(format!("block-{index}")),
                source: format!("source {index}"),
                translation: long.clone(),
                bounds: local_rect(0, index * 40, 440, 36),
                fragments: vec![local_rect(0, index * 40, 440, 36)],
                complete: true,
                confidence_milli: 900,
            })
            .collect::<Vec<_>>();

        let plan = plan_screen_result_layout(
            crop_size(440, 320),
            &blocks,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 472.0,
                height: 390.0,
            },
            &normal_measurer(),
        );

        assert_eq!(plan.content_width as f32, plan.image_width);
        assert!(
            plan.blocks
                .iter()
                .filter(|block| block.placed)
                .all(|block| block.x + block.width <= plan.image_width)
        );
    }

    #[test]
    fn standalone_numbers_and_unchanged_text_remain_visible_from_the_original_image() {
        assert!(!translation_needs_visual_replacement("45", "45"));
        assert!(!translation_needs_visual_replacement("275", "275"));
        assert!(!translation_needs_visual_replacement(
            "https://example.com",
            "https://example.com"
        ));
        assert!(translation_needs_visual_replacement(
            "RADIUS: 450",
            "РАДИУС: 450"
        ));
    }

    #[test]
    fn unchanged_alphabetic_text_keeps_pixels_and_an_edit_target() {
        let plan = plan_screen_result_layout(
            crop_size(300, 120),
            &[BlockLayoutInput {
                quad: None,
                fragment_quads: Vec::new(),
                block_id: ScreenBlockId::from("proper-name"),
                source: "Nimbus".into(),
                translation: "Nimbus".into(),
                bounds: local_rect(20, 20, 100, 24),
                fragments: vec![local_rect(20, 20, 100, 24)],
                complete: true,
                confidence_milli: 970,
            }],
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 500.0,
                height: 300.0,
            },
            &normal_measurer(),
        );
        assert!(!plan.blocks[0].placed);
        assert!(plan.blocks[0].editable_source);
        assert!(plan.masks.is_empty());
    }

    fn nimbus_layout_inputs() -> Vec<BlockLayoutInput> {
        let rows = [
            ("NIMBUS", "НИМБУС", 140, 23, 111, 30),
            (
                "SCEPTER GRANTS NEW ABILITY",
                "СКИПЕТР ДАЁТ НОВУЮ СПОСОБНОСТЬ",
                145,
                56,
                254,
                28,
            ),
            (
                "Creates a storm cloud anywhere on the map that automatically casts",
                "Создаёт грозовое облако в выбранной точке карты",
                141,
                84,
                511,
                26,
            ),
            (
                "Lightning Bolt on nearby enemies.",
                "Оно автоматически выпускает молнии в ближайших врагов.",
                142,
                106,
                259,
                26,
            ),
            ("ABILITY: Point Target", "ЦЕЛЬ: точка", 34, 166, 143, 20),
            (
                "PIERCES SPELL IMMUNITY: No",
                "ПРОБИВАЕТ НЕВОСПРИИМЧИВОСТЬ: нет",
                338,
                166,
                207,
                20,
            ),
            (
                "DAMAGE TYPE: Magical",
                "ТИП УРОНА: магический",
                34,
                187,
                161,
                19,
            ),
            ("DURATION:", "ДЛИТЕЛЬНОСТЬ:", 34, 228, 88, 19),
            ("30", "30", 116, 229, 25, 16),
            (
                "LIGHTNING BOLT BASE COOLDOWN: 2.5",
                "БАЗОВАЯ ПЕРЕЗАРЯДКА МОЛНИИ: 2.5",
                34,
                252,
                284,
                19,
            ),
            ("RADIUS: 450", "РАДИУС: 450", 34, 276, 92, 20),
            (
                "HITS TO DESTROY: 8",
                "УДАРОВ ДЛЯ УНИЧТОЖЕНИЯ: 8",
                35,
                301,
                148,
                17,
            ),
            (
                "CREEP HITS TO DESTROY: 16",
                "УДАРОВ КРИПОВ ДЛЯ УНИЧТОЖЕНИЯ: 16",
                35,
                324,
                202,
                20,
            ),
            ("45", "45", 60, 362, 22, 17),
            ("275", "275", 619, 363, 29, 17),
            (
                "Where the thunder god's ire grows, storm clouds quickly gather.",
                "Там, где растёт гнев бога грома, быстро собираются грозовые облака.",
                47,
                408,
                371,
                23,
            ),
        ];
        rows.into_iter()
            .enumerate()
            .map(
                |(index, (source, translation, x, y, width, height))| BlockLayoutInput {
                    quad: None,
                    fragment_quads: Vec::new(),
                    block_id: ScreenBlockId::from(format!("nimbus-{index}")),
                    source: source.to_owned(),
                    translation: translation.to_owned(),
                    bounds: CropLocalRect {
                        x,
                        y,
                        width,
                        height,
                    },
                    fragments: vec![CropLocalRect {
                        x,
                        y,
                        width,
                        height,
                    }],
                    complete: true,
                    confidence_milli: 980,
                },
            )
            .collect()
    }

    #[test]
    fn adjacent_unchanged_nimbus_duration_remains_visible_with_translated_label() {
        let inputs = nimbus_layout_inputs();
        let plan = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 740.0,
                height: 540.0,
            },
            &normal_measurer(),
        );
        let label = &plan.blocks[7];
        let value = &plan.blocks[8];
        assert_eq!(label.translation, "ДЛИТЕЛЬНОСТЬ:");
        assert_eq!(label.display_translation, "ДЛИТЕЛЬНОСТЬ: 30");
        assert!(label.placed && !label.overflow);
        assert_eq!(value.translation, "30");
        assert!(!value.replace_source && !value.placed);
        assert_eq!(
            plan.masks
                .iter()
                .filter(|mask| mask.block_id == value.block_id)
                .count(),
            1
        );
    }

    #[test]
    fn adjacent_number_is_only_repainted_when_the_image_label_covers_it() {
        let mut inputs = nimbus_layout_inputs();
        inputs[7].translation = "Длительность".into(); // User edit has no colon.
        let long = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 740.0,
                height: 540.0,
            },
            &normal_measurer(),
        );
        // The source label is set in capitals, so is its translation.
        assert_eq!(long.blocks[7].display_translation, "ДЛИТЕЛЬНОСТЬ 30");
        assert_eq!(
            long.masks
                .iter()
                .filter(|mask| mask.block_id == long.blocks[8].block_id)
                .count(),
            1
        );

        inputs[7].translation = "Срок".into();
        let short = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 740.0,
                height: 540.0,
            },
            &normal_measurer(),
        );
        assert_eq!(short.blocks[7].display_translation, "СРОК");
        assert!(
            short
                .masks
                .iter()
                .all(|mask| mask.block_id != short.blocks[8].block_id)
        );

        let text = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::Translation,
            LogicalWorkArea {
                width: 740.0,
                height: 540.0,
            },
            &normal_measurer(),
        );
        assert_eq!(text.blocks[7].display_translation, "Срок");
        assert_eq!(text.blocks[8].display_translation, "30");
        assert!(text.masks.is_empty());
    }

    #[test]
    fn edited_label_with_its_own_adjacent_value_is_not_duplicated() {
        let mut inputs = nimbus_layout_inputs();
        for (translation, expected) in [
            ("Продолжительность: 30", "Продолжительность: 30"),
            ("Продолжительность:30", "Продолжительность:30"),
            ("Продолжительность:130", "Продолжительность:130 30"),
            ("Срок: 30", "Срок: 30"),
            ("Срок:30", "Срок:30"),
        ] {
            inputs[7].translation = translation.into();
            let plan = plan_screen_result_layout(
                crop_size(682, 466),
                &inputs,
                ResultViewMode::OnImage,
                LogicalWorkArea {
                    width: 740.0,
                    height: 540.0,
                },
                &normal_measurer(),
            );
            assert_eq!(plan.blocks[7].translation, translation);
            // Drawn in capitals like the source label.
            assert_eq!(plan.blocks[7].display_translation, expected.to_uppercase());
            assert_eq!(plan.blocks[8].translation, "30");
            if translation.starts_with("Срок:") {
                let label = &plan.blocks[7];
                let value = &plan.blocks[8];
                assert!(!super::rectangles_overlap(
                    (label.x, label.y, label.width, label.height),
                    (
                        value.source_x,
                        value.source_y,
                        value.source_width,
                        value.source_height
                    ),
                ));
            }
            assert_eq!(
                plan.masks
                    .iter()
                    .filter(|mask| mask.block_id == plan.blocks[8].block_id)
                    .count(),
                1
            );
        }

        for translation in ["Продолжительность:30", "Срок:30"] {
            inputs[7].translation = translation.into();
            for mode in [
                ResultViewMode::Translation,
                ResultViewMode::Original,
                ResultViewMode::Dual,
            ] {
                let plan = plan_screen_result_layout(
                    crop_size(682, 466),
                    &inputs,
                    mode,
                    LogicalWorkArea {
                        width: 740.0,
                        height: 540.0,
                    },
                    &normal_measurer(),
                );
                let shown = if mode == ResultViewMode::Dual {
                    translation.to_uppercase()
                } else {
                    translation.to_owned()
                };
                assert_eq!(plan.blocks[7].display_translation, shown);
                assert_eq!(plan.blocks[8].translation, "30");
                if mode == ResultViewMode::Dual {
                    assert_eq!(
                        plan.masks
                            .iter()
                            .filter(|mask| mask.block_id == plan.blocks[8].block_id)
                            .count(),
                        1
                    );
                } else {
                    assert!(plan.masks.is_empty());
                }
            }
        }
    }

    #[test]
    fn nimbus_capture_masks_only_detected_text_rows_and_keeps_numeric_icon_values() {
        let inputs = nimbus_layout_inputs();

        let plan = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 1280.0,
                height: 900.0,
            },
            &normal_measurer(),
        );
        let masked_area = plan
            .masks
            .iter()
            .map(|mask| mask.width * mask.height)
            .sum::<f32>();

        assert_eq!(plan.blocks.len(), 16);
        assert_eq!(plan.content_width as f32, plan.image_width);
        assert!(masked_area < plan.image_width * plan.image_height * 0.25);
        for value in ["30", "45", "275"] {
            let block = plan
                .blocks
                .iter()
                .find(|block| block.source.trim() == value)
                .unwrap();
            assert!(!block.replace_source, "{value} must remain in the image");
        }
        assert!(
            plan.blocks
                .iter()
                .filter(|block| block.replace_source)
                .all(|block| block.placed || block.not_placeable)
        );
        assert!(
            plan.masks
                .iter()
                .all(|mask| mask.block_id.as_str() != "nimbus-13")
        );
        assert!(
            plan.masks
                .iter()
                .all(|mask| mask.block_id.as_str() != "nimbus-14")
        );
    }

    #[test]
    fn impossible_measured_text_is_clipped_locally_without_discarding_its_data() {
        let mut inputs = nimbus_layout_inputs();
        inputs[0].translation =
            "A pathological paragraph that cannot fit this screenshot ".repeat(80);
        let plan = plan_screen_result_layout(
            crop_size(682, 466),
            &inputs,
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 740.0,
                height: 540.0,
            },
            &FakeMeasurer {
                height_multiplier: 20.0,
            },
        );

        assert!(plan.blocks.iter().all(|block| !block.callout));
        assert!(
            plan.blocks
                .iter()
                .filter(|block| block.replace_source)
                .all(|block| block.placed)
        );
        assert_eq!(plan.content_height as f32, plan.image_height);
        assert!(plan.blocks.iter().any(|block| block.overflow));
        for (row, input) in plan.blocks.iter().zip(inputs) {
            assert_eq!(row.translation, input.translation);
            assert!(row.y + row.height <= plan.image_height + 0.5);
        }
    }

    #[test]
    fn nimbus_small_work_area_keeps_all_translation_labels_inside_the_image() {
        let plan = plan_screen_result_layout(
            crop_size(682, 466),
            &nimbus_layout_inputs(),
            ResultViewMode::OnImage,
            LogicalWorkArea {
                width: 360.0,
                height: 280.0,
            },
            &normal_measurer(),
        );

        assert_eq!(plan.content_width as f32, plan.image_width);
        assert!(
            plan.blocks
                .iter()
                .filter(|row| row.replace_source)
                .all(|row| row.placed)
        );
        assert_eq!(plan.content_height as f32, plan.image_height);
        assert!(plan.blocks.iter().all(|row| !row.callout));
        assert!(plan.blocks.iter().filter(|row| row.placed).all(|row| {
            row.x >= 0.0
                && row.y >= 0.0
                && row.x + row.width <= plan.image_width
                && row.y + row.height <= plan.content_height as f32
        }));
    }

    #[test]
    fn render_recorded_screen_result_when_requested() {
        use std::{fs, io::BufReader, io::BufWriter, sync::Arc};

        use rust_platform_windows::screen_capture::RgbaFrame;
        use rust_protocol::PhysicalRect;
        use slint::{ComponentHandle, LogicalSize};

        let Some(sample_path) = std::env::var_os("SAYFLEX_SCREEN_SAMPLE_PNG") else {
            return;
        };
        let Some(output_dir) = std::env::var_os("SAYFLEX_SCREEN_SAMPLE_OUTPUT") else {
            return;
        };
        // Slint's minimal software renderer ignores arbitrary rotation. Use
        // the headless Skia renderer for evidence of angled labels.
        let renderer =
            std::env::var("SAYFLEX_SCREEN_SAMPLE_RENDERER").unwrap_or_else(|_| "skia".to_owned());
        slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: false,
                renderer_name: Some(renderer.into()),
            },
        )))
        .expect("testing platform should initialize once");

        let sample_path = std::path::Path::new(&sample_path);
        let decoder = png::Decoder::new(BufReader::new(
            fs::File::open(sample_path).expect("sample PNG should open"),
        ));
        let mut reader = decoder.read_info().expect("sample PNG should decode");
        let mut pixels = vec![0_u8; reader.output_buffer_size().unwrap()];
        let info = reader
            .next_frame(&mut pixels)
            .expect("sample PNG should contain one frame");
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        pixels.truncate(info.buffer_size());
        let metadata_path = std::env::var_os("SAYFLEX_SCREEN_SAMPLE_METADATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| sample_path.with_extension("json"));
        let metadata: crate::screenshot_store::ScreenshotMetadata =
            serde_json::from_reader(BufReader::new(
                fs::File::open(&metadata_path).expect("matching screenshot metadata should open"),
            ))
            .expect("screenshot metadata should decode");
        assert_eq!((metadata.width, metadata.height), (info.width, info.height));
        assert!(
            !metadata.translations.is_empty(),
            "render evidence needs completed translations"
        );
        let crop_rect = PhysicalRect {
            x: metadata.crop_x,
            y: metadata.crop_y,
            width: info.width,
            height: info.height,
        };
        let frame = RgbaFrame::try_new(crop_rect, info.width * 4, pixels)
            .expect("sample pixels should form a capture frame");
        let snapshot = crate::screen_result::ScreenResultSnapshot {
            source_uncertain: metadata.source_uncertain,
            route_capabilities: metadata.route_capabilities,
            unavailable_provider: metadata.unavailable_provider,
            request_id: metadata.request_id,
            capture_id: metadata.request_id,
            revision: metadata.revision,
            crop: Some(Arc::new(frame)),
            crop_rect,
            blocks: metadata
                .blocks
                .iter()
                .map(|block| {
                    let translation = metadata
                        .translations
                        .iter()
                        .find(|translation| translation.block_id == block.block_id)
                        .expect("every recorded source block needs its translation result");
                    crate::screen_result::ScreenResultBlockSnapshot {
                        ocr_readings_disagree: block.ocr_readings_disagree,
                        quad: block.quad,
                        fragment_quads: block.fragment_quads.clone(),
                        block_id: block.block_id.clone(),
                        source: block.source_text.clone(),
                        translation: translation.translated_text.clone(),
                        completion: translation.completion,
                        failure_message: translation.failure_message.clone(),
                        bounds: block.bounds,
                        fragments: block.fragments.clone(),
                        confidence_milli: block.confidence_milli,
                    }
                })
                .collect(),
            context: metadata.context.clone(),
            created_unix_ms: metadata.created_unix_ms,
            expires_unix_ms: metadata.expires_unix_ms,
        };

        let preview = crate::ScreenTranslationWindow::new().expect("preview should instantiate");
        if let Ok(mode) = std::env::var("SAYFLEX_SCREEN_SAMPLE_MODE") {
            let mode = match mode.as_str() {
                "translation" => 0,
                "original" => 1,
                "dual" => 2,
                "on-image" => 3,
                _ => panic!("unknown sample view mode: {mode}"),
            };
            preview.set_screen_view_mode(mode);
        }
        if std::env::var("SAYFLEX_SCREEN_SAMPLE_TRANSLATING").as_deref() == Ok("1") {
            preview.set_screen_translating(true);
        }
        let layouts = super::apply_snapshot(&preview, &snapshot, None)
            .expect("snapshot should bind to the real view");
        if let Ok(expected) = std::env::var("SAYFLEX_SCREEN_SAMPLE_CUT") {
            use crate::screen_result::ScreenCopyMode;

            let cut = layouts
                .iter()
                .enumerate()
                .filter_map(|(index, row)| row.cut_source_line.map(|line| (index, row, line)))
                .collect::<Vec<_>>();
            if expected == "none" {
                assert!(cut.is_empty(), "an ordinary ending was marked as cut");
            } else {
                let (id, right_edge) = expected.split_once(':').expect("cut sample uses id:right");
                let [(index, row, line)] = cut.as_slice() else {
                    panic!("expected one cut row, found {cut:?}");
                };
                assert_eq!(row.block_id.as_str(), id);
                assert_eq!(
                    line.x + line.width as i32,
                    right_edge.parse::<i32>().unwrap()
                );
                assert!(row.display_translation.ends_with('…'));
                if preview.get_screen_view_mode() == 3 {
                    assert!(row.placed && !row.overflow);
                    if let Some((_, last)) = row.text_lines.last() {
                        assert!(last.ends_with('…'), "{last}");
                    }
                }
                let document_text = snapshot.blocks[*index].translation.as_str();
                assert_eq!(row.translation, document_text);
                assert_eq!(
                    snapshot
                        .copy_contents(ScreenCopyMode::Selected, Some(*index), "")
                        .as_deref(),
                    Some(document_text)
                );
                eprintln!(
                    "sample-cut id={id:?} proof={line:?} display={:?} copy={document_text:?}",
                    row.display_translation
                );
            }
        }
        if let Some(frame) = snapshot.crop.as_deref() {
            for (index, (block, layout)) in snapshot.blocks.iter().zip(&layouts).enumerate() {
                let inputs = snapshot
                    .blocks
                    .iter()
                    .map(|block| super::BlockLayoutInput {
                        quad: None,
                        fragment_quads: Vec::new(),
                        block_id: block.block_id.clone(),
                        source: block.source.clone(),
                        translation: block.translation.clone(),
                        bounds: super::CropLocalRect::from_ocr_bounds(block.bounds),
                        fragments: Vec::new(),
                        complete: true,
                        confidence_milli: block.confidence_milli,
                    })
                    .collect::<Vec<_>>();
                let metrics = crate::screen_inpaint::glyph_metrics(
                    frame,
                    super::pixel_rect(inputs[index].bounds),
                    super::horizontal_reach(index, &inputs),
                );
                eprintln!(
                    "{:?} box={:?} glyphs={:?} -> label=({:.0},{:.0},{:.0},{:.0}) font={:.1} bold={} text={:?}",
                    block.source,
                    block.bounds,
                    metrics,
                    layout.x,
                    layout.y,
                    layout.width,
                    layout.height,
                    layout.font_size,
                    layout.bold,
                    layout.display_translation
                );
                let status = if layout.dual_pair {
                    "paired"
                } else if layout.placed && layout.callout && !layout.replace_source {
                    "attached"
                } else if layout.placed && layout.replace_source {
                    if layout.overflow { "partial" } else { "full" }
                } else if block.completion == rust_protocol::BlockCompletion::Completed
                    && block.failure_message.is_none()
                    && !super::translation_needs_visual_replacement(
                        &block.source,
                        &block.translation,
                    )
                {
                    "unchanged"
                } else {
                    "missing"
                };
                eprintln!(
                    "sample-layout id={:?} status={} rect=({:.3},{:.3},{:.3},{:.3}) original={:?}",
                    block.block_id.as_str(),
                    status,
                    layout.x,
                    layout.y,
                    layout.width,
                    layout.height,
                    block.source
                );
                for (part, ((x, y, width, height), words)) in layout.text_lines.iter().enumerate() {
                    eprintln!(
                        "sample-layout-line id={:?} part={part} rect=({x:.3},{y:.3},{width:.3},{height:.3}) text={words:?}",
                        block.block_id.as_str()
                    );
                }
            }
        }
        preview
            .show()
            .expect("preview should show on testing backend");
        let qa_viewport = std::env::var("SAYFLEX_SCREEN_SAMPLE_VIEWPORT")
            .ok()
            .and_then(|value| {
                let (width, height) = value.split_once('x')?;
                Some((width.parse::<f32>().ok()?, height.parse::<f32>().ok()?))
            })
            .unwrap_or((
                preview.get_screen_content_width(),
                preview.get_screen_content_height() + 38.0,
            ));
        preview
            .window()
            .set_size(LogicalSize::new(qa_viewport.0, qa_viewport.1));
        let rendered = preview
            .window()
            .take_snapshot()
            .expect("screen result should render");

        let output_dir = std::path::Path::new(&output_dir);
        fs::create_dir_all(output_dir).expect("sample output directory should be creatable");
        fs::copy(sample_path, output_dir.join("screen-original.png"))
            .expect("original evidence should copy");
        let file = fs::File::create(output_dir.join("screen-result.png"))
            .expect("result evidence should be creatable");
        let mut encoder =
            png::Encoder::new(BufWriter::new(file), rendered.width(), rendered.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("result PNG header should be valid")
            .write_image_data(rendered.as_bytes())
            .expect("result PNG should be written");
        if let Some(notice_path) = std::env::var_os("SAYFLEX_QA_INSERTION_NOTICE_IMAGE") {
            slint::select_bundled_translation("ru").expect("Russian notice strings");
            let notice = crate::InsertionNotice::new().expect("native notice component");
            notice.set_reason(
                crate::localization::text(
                    crate::localization::UiLocale::Russian,
                    crate::localization::UiText::InsertFailedTargetChanged,
                )
                .into(),
            );
            notice.set_preview(
                "Добавь проверку обновления и сообщи, когда можно повторить перевод.".into(),
            );
            notice.set_prepared(true);
            notice.show().expect("notice should render offscreen");
            let frame = notice.window().take_snapshot().expect("notice pixels");
            let mut png = png::Encoder::new(
                BufWriter::new(fs::File::create(notice_path).expect("notice output file")),
                frame.width(),
                frame.height(),
            );
            png.set_color(png::ColorType::Rgba);
            png.set_depth(png::BitDepth::Eight);
            png.write_header()
                .unwrap()
                .write_image_data(frame.as_bytes())
                .unwrap();
            notice.hide().expect("notice should close");
        }
        if std::env::var_os("SAYFLEX_SCREEN_SAMPLE_EXPORT_PNG").is_some() {
            use crate::screen_image_export::{ImageProjection, render_translated_frame};

            let projection = (preview.get_screen_view_mode() == 3)
                .then(|| ImageProjection::from_window(&preview).expect("visible image projection"));
            let mode = preview.get_screen_view_mode();
            let image = std::thread::spawn(move || render_translated_frame(&snapshot, projection))
                .join()
                .expect("offscreen renderer should finish")
                .expect("recorded example must contain exportable translated text");
            assert_eq!(preview.get_screen_view_mode(), mode);
            crate::screenshot_store::save_frame_permanent(
                &image.frame,
                &output_dir.join("screen-translated.png"),
            )
            .expect("translated PNG should be written");
            eprintln!(
                "PNG overlay coverage {} of {}",
                image.coverage.applied, image.coverage.total
            );
            eprintln!(
                "PNG placement replaced={} attached={}",
                image.coverage.applied - image.coverage.attached,
                image.coverage.attached
            );
        }
    }

    fn overlaps(left: &super::BlockLayout, right: &super::BlockLayout) -> bool {
        left.x < right.x + right.width
            && right.x < left.x + left.width
            && left.y < right.y + right.height
            && right.y < left.y + left.height
    }

    /// Whether two labels' text collides, beyond the leading their line
    /// boxes may share.
    fn text_collides(left: &super::BlockLayout, right: &super::BlockLayout) -> bool {
        let shared = (left.y + left.height).min(right.y + right.height) - left.y.max(right.y);
        overlaps(left, right) && shared > super::LEADING_OVERLAP * left.height.min(right.height)
    }

    #[test]
    fn expired_pixels_fall_back_to_the_text_projection() {
        assert_eq!(
            visible_mode(ResultViewMode::OnImage, false),
            ResultViewMode::Translation
        );
        assert_eq!(
            visible_mode(ResultViewMode::Dual, true),
            ResultViewMode::Dual
        );
        assert_eq!(visible_ui_mode(3, false), 0);
        assert_eq!(visible_ui_mode(1, false), 1);
        assert_eq!(visible_ui_mode(2, true), 2);
        assert_eq!(visible_ui_mode(99, true), 0);
    }

    #[test]
    fn screen_result_window_is_ordinary_until_the_user_pins_it() {
        let ordinary = ScreenResultWindowMode::new(false);
        assert!(!ordinary.topmost());

        let pinned = ScreenResultWindowMode::new(true);
        assert!(pinned.topmost());
    }

    #[test]
    fn snapshot_refresh_preserves_only_a_live_inline_editor() {
        assert!(preserve_editor_on_snapshot_refresh(true, true));
        assert!(!preserve_editor_on_snapshot_refresh(false, true));
        assert!(!preserve_editor_on_snapshot_refresh(true, false));
    }

    fn local_rect(x: i32, y: i32, width: u32, height: u32) -> CropLocalRect {
        CropLocalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn crop_size(width: u32, height: u32) -> CropPixelSize {
        CropPixelSize { width, height }
    }
}
