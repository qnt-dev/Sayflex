// The owner is introduced before the block-translation and correction views
// that consume its full API. Keeping the complete mutation boundary here is
// intentional; the following plan slices wire each method without duplicating
// state in UI code.
#![allow(dead_code)]

#[cfg(test)]
mod receipt_probe;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use rust_ocr_engine::{
    ReconstructedElement, ReconstructedVisualRow, reconstruct_visual_paragraphs,
    reconstruct_visual_rows,
};
use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::{
    BlockCompletion, PhysicalQuad, PhysicalRect, RequestId, ScreenBlockId, ScreenTextBlock,
    SourceContext, TranslatedScreenBlock, TranslationBackendCapabilities,
};

use crate::translator_status::ScreenUnavailableProvider;

const LOW_CONFIDENCE_MILLI: u16 = 650;
pub(crate) const MIN_ADMITTED_OCR_CONFIDENCE_MILLI: u16 = 350;
pub(crate) const DEFAULT_SCREENSHOT_RETENTION_MS: u64 = 24 * 60 * 60 * 1_000;

pub(crate) fn screen_blocks_from_ocr(elements: Vec<ReconstructedElement>) -> Vec<ScreenTextBlock> {
    let rows = reconstruct_visual_paragraphs(&reconstruct_visual_rows(&elements));
    group_overlapping_captions(rows)
        .into_iter()
        .enumerate()
        .map(|(index, row)| ScreenTextBlock {
            quad: row.quad,
            fragment_quads: row.fragment_quads,
            block_id: ScreenBlockId::from(format!("screen-block-{index:04}")),
            source_text: row.text,
            bounds: row.bounds,
            fragments: row.fragments,
            confidence_milli: row.confidence_milli,
            ocr_readings_disagree: row.ocr_readings_disagree,
        })
        .collect()
}

/// OCR boxes for stacked lettering can overlap well beyond normal line padding.
/// The two fragments remain available to protect the lettering when drawing.
pub(crate) fn overlapping_caption_fragments(upper: PhysicalRect, lower: PhysicalRect) -> bool {
    let (left, top, right, bottom) = rect_edges(upper);
    let (next_left, next_top, next_right, next_bottom) = rect_edges(lower);
    let shared_width = right.min(next_right) - left.max(next_left);
    let shared_height = bottom - next_top;
    let width = i64::from(upper.width.min(lower.width));
    let height = i64::from(upper.height.min(lower.height));
    width > 0
        && height > 0
        && top < next_top
        && bottom < next_bottom
        && shared_width * 3 >= width * 2
        && shared_height * 4 >= height
        && shared_height * 4 <= height * 3
}

fn short_caption_acronym(text: &str) -> bool {
    (2..=6).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_uppercase())
}

fn short_caption_detail(text: &str) -> bool {
    (2..=20).contains(&text.chars().count()) && text.chars().all(char::is_lowercase)
}

pub(crate) fn is_grouped_caption_text(text: &str) -> bool {
    text.split_once(' ')
        .is_some_and(|(upper, lower)| short_caption_acronym(upper) && short_caption_detail(lower))
}

fn group_overlapping_captions(
    mut rows: Vec<ReconstructedVisualRow>,
) -> Vec<ReconstructedVisualRow> {
    let reliable_fragment = |row: &ReconstructedVisualRow| {
        row.confidence_milli >= LOW_CONFIDENCE_MILLI
            && !row.ocr_readings_disagree
            && row.fragments.len() == 1
            && row.fragment_quads.len() == 1
    };
    let details = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| reliable_fragment(row) && short_caption_detail(row.text.trim()))
        .collect::<Vec<_>>();
    let mut groups = Vec::new();
    let mut owners = vec![0_usize; rows.len()];
    for (index, upper) in rows.iter().enumerate() {
        let acronym = upper.text.trim();
        if !reliable_fragment(upper) || !short_caption_acronym(acronym) {
            continue;
        }
        let mut matches = details
            .iter()
            .filter(|(_, lower)| overlapping_caption_fragments(upper.bounds, lower.bounds));
        if let Some(&(detail, lower)) = matches.next() {
            owners[detail] += 1;
            // Each fragment must belong to exactly one candidate, even if a
            // competing upper fragment has more than one possible detail.
            let mut multiple = false;
            for &(other, _) in matches {
                owners[other] += 1;
                multiple = true;
            }
            if !multiple
                && let Some(bounds) = fragment_bounds(&[upper.bounds, lower.bounds])
                && rows.iter().enumerate().all(|(other, row)| {
                    other == index || other == detail || !contains_rect_center(bounds, row.bounds)
                })
            {
                groups.push((index, detail, bounds));
            }
        }
    }
    let mut grouped_details = vec![false; rows.len()];
    for (index, detail, bounds) in groups {
        if owners[detail] != 1 {
            continue;
        }
        let lower = &rows[detail];
        let (fragment, quad, confidence) = (
            lower.fragments[0],
            lower.fragment_quads[0],
            lower.confidence_milli,
        );
        let text = format!("{} {}", rows[index].text.trim(), lower.text.trim());
        let upper = &mut rows[index];
        upper.text = text;
        upper.bounds = bounds;
        upper.quad = None;
        upper.fragments.push(fragment);
        upper.fragment_quads.push(quad);
        upper.confidence_milli = upper.confidence_milli.min(confidence);
        grouped_details[detail] = true;
    }
    rows.into_iter()
        .zip(grouped_details)
        .filter_map(|(row, grouped)| (!grouped).then_some(row))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocumentError {
    EmptyDocument,
    EmptyBlockId,
    DuplicateBlockId,
    InvalidBlockBounds,
    UnknownBlockId,
    MissingBlockId,
    RequestMismatch,
    RevisionMismatch,
    DirectionMismatch,
    ConflictingPartial,
    MachineResultAlreadyApplied,
    EmptyUserEdit,
    IncompleteBlock,
    LanguageDirectionUnavailable,
    TranslationInProgress,
    PixelsExpired,
    RetryUnavailable,
    InvalidOcrEdit,
}

pub(crate) enum OcrBlockEdit {
    Replace(String),
    Split {
        first: String,
        second: String,
        cut_fragment: usize,
    },
    MergeNext,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OcrSplitBoundary {
    pub(crate) cut_fragment: usize,
    pub(crate) before: PhysicalRect,
    pub(crate) after: PhysicalRect,
}

pub(crate) fn parse_ocr_split(text: &str) -> Option<(&str, &str)> {
    let (first, second) = text.split_once('\n')?;
    if second.contains('\n') {
        return None;
    }
    let first = first.trim();
    let second = second.trim();
    (!first.is_empty() && !second.is_empty()).then_some((first, second))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreservationKind {
    Number,
    Url,
    Placeholder,
    ProtectedSymbol,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreservationWarning {
    pub(crate) kind: PreservationKind,
    pub(crate) token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserTranslationEdit {
    text: String,
}

impl UserTranslationEdit {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScreenBlockState {
    pub(crate) source: String,
    pub(crate) bounds: PhysicalRect,
    pub(crate) fragments: Vec<PhysicalRect>,
    pub(crate) quad: Option<PhysicalQuad>,
    pub(crate) fragment_quads: Vec<PhysicalQuad>,
    pub(crate) confidence_milli: u16,
    pub(crate) ocr_readings_disagree: bool,
    pub(crate) machine: Option<TranslatedScreenBlock>,
    pub(crate) user_edit: Option<UserTranslationEdit>,
    warnings: Vec<PreservationWarning>,
}

#[derive(Debug, Clone)]
pub(crate) struct ScreenResultBlockSnapshot {
    pub(crate) block_id: ScreenBlockId,
    pub(crate) source: String,
    pub(crate) translation: String,
    pub(crate) completion: BlockCompletion,
    pub(crate) failure_message: Option<String>,
    pub(crate) bounds: PhysicalRect,
    pub(crate) fragments: Vec<PhysicalRect>,
    pub(crate) quad: Option<PhysicalQuad>,
    pub(crate) fragment_quads: Vec<PhysicalQuad>,
    pub(crate) confidence_milli: u16,
    pub(crate) ocr_readings_disagree: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ScreenResultSnapshot {
    pub(crate) request_id: RequestId,
    pub(crate) capture_id: RequestId,
    pub(crate) revision: u64,
    pub(crate) source_uncertain: bool,
    pub(crate) route_capabilities: Option<TranslationBackendCapabilities>,
    pub(crate) unavailable_provider: Option<ScreenUnavailableProvider>,
    pub(crate) crop: Option<Arc<RgbaFrame>>,
    pub(crate) crop_rect: PhysicalRect,
    pub(crate) blocks: Vec<ScreenResultBlockSnapshot>,
    pub(crate) context: SourceContext,
    pub(crate) created_unix_ms: u64,
    pub(crate) expires_unix_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenCopyMode {
    Selected,
    Translation,
    Original,
    Both,
}

impl ScreenCopyMode {
    pub(crate) fn from_ui(value: &str) -> Option<Self> {
        match value {
            "selected" => Some(Self::Selected),
            "translation" => Some(Self::Translation),
            "original" => Some(Self::Original),
            "both" => Some(Self::Both),
            _ => None,
        }
    }
}

impl ScreenResultBlockSnapshot {
    pub(crate) fn copyable_translation(&self) -> Option<&str> {
        (self.completion == BlockCompletion::Completed
            && self.failure_message.is_none()
            && !self.translation.trim().is_empty())
        .then_some(self.translation.as_str())
    }
}

impl ScreenResultSnapshot {
    pub(crate) fn all_source_text_retained(&self) -> bool {
        self.blocks
            .iter()
            .any(|block| block.source.chars().any(char::is_alphabetic))
            && self.blocks.iter().all(|block| {
                block.copyable_translation().map(str::trim) == Some(block.source.trim())
            })
    }

    pub(crate) fn copy_snapshot(&self) -> ScreenCopySnapshot {
        ScreenCopySnapshot {
            rows: self
                .blocks
                .iter()
                .map(|block| ScreenCopyRow {
                    source: block.source.clone(),
                    translation: block.copyable_translation().map(str::to_owned),
                })
                .collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn copy_contents(
        &self,
        mode: ScreenCopyMode,
        selected: Option<usize>,
        not_translated: &str,
    ) -> Option<String> {
        self.copy_snapshot()
            .contents(mode, selected, not_translated)
    }
}

struct ScreenCopyRow {
    source: String,
    translation: Option<String>,
}

#[derive(Default)]
pub(crate) struct ScreenCopySnapshot {
    rows: Vec<ScreenCopyRow>,
}

impl ScreenCopySnapshot {
    pub(crate) fn contents(
        &self,
        mode: ScreenCopyMode,
        selected: Option<usize>,
        not_translated: &str,
    ) -> Option<String> {
        let text = match mode {
            ScreenCopyMode::Selected => {
                let row = self.rows.get(selected?)?;
                row.translation.as_ref().unwrap_or(&row.source).clone()
            }
            ScreenCopyMode::Translation => self
                .rows
                .iter()
                .filter_map(|row| row.translation.as_deref())
                .collect::<Vec<_>>()
                .join("\n\n"),
            ScreenCopyMode::Original => self
                .rows
                .iter()
                .map(|row| row.source.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            ScreenCopyMode::Both => self
                .rows
                .iter()
                .map(|row| {
                    format!(
                        "{}\n{}",
                        row.source,
                        row.translation.as_deref().unwrap_or(not_translated)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        (!text.trim().is_empty()).then_some(text)
    }
}

impl ScreenBlockState {
    pub(crate) fn low_confidence(&self) -> bool {
        self.confidence_milli < LOW_CONFIDENCE_MILLI
    }

    pub(crate) fn warnings(&self) -> &[PreservationWarning] {
        &self.warnings
    }

    fn effective_translation(&self) -> Option<&str> {
        self.user_edit
            .as_ref()
            .map(|edit| edit.text.as_str())
            .or_else(|| {
                self.machine
                    .as_ref()
                    .map(|machine| machine.translated_text.as_str())
            })
    }

    fn is_safe_for_copy(&self) -> bool {
        self.user_edit.is_some()
            || self
                .machine
                .as_ref()
                .is_some_and(|machine| machine.completion == BlockCompletion::Completed)
    }

    fn is_unchanged_numeric(&self, text: &str) -> bool {
        self.source == text && rust_app_core::text_values::is_numeric_only_text(&self.source)
    }

    fn refresh_warnings(&mut self) {
        self.warnings = self
            .effective_translation()
            .map(|translation| preservation_warnings(&self.source, translation))
            .unwrap_or_default();
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ScreenTranslationDocument {
    request_id: RequestId,
    capture_id: RequestId,
    revision: u64,
    machine_base_revision: u64,
    machine_applied: bool,
    source_uncertain: bool,
    route_capabilities: Option<TranslationBackendCapabilities>,
    unavailable_provider: Option<ScreenUnavailableProvider>,
    retry_blocks: Option<HashSet<ScreenBlockId>>,
    crop: Option<Arc<RgbaFrame>>,
    crop_rect: PhysicalRect,
    reading_order: Vec<ScreenBlockId>,
    blocks: HashMap<ScreenBlockId, ScreenBlockState>,
    pub(crate) context: SourceContext,
    pub(crate) created_unix_ms: u64,
    pub(crate) expires_unix_ms: u64,
}

pub(crate) struct PersistedScreenResult {
    pub(crate) request_id: RequestId,
    pub(crate) crop: Arc<RgbaFrame>,
    pub(crate) blocks: Vec<ScreenTextBlock>,
    pub(crate) translations: Vec<TranslatedScreenBlock>,
    pub(crate) source_uncertain: bool,
    pub(crate) route_capabilities: Option<TranslationBackendCapabilities>,
    pub(crate) unavailable_provider: Option<ScreenUnavailableProvider>,
    pub(crate) context: SourceContext,
    pub(crate) revision: u64,
    pub(crate) created_unix_ms: u64,
    pub(crate) expires_unix_ms: u64,
}

impl ScreenTranslationDocument {
    pub(crate) fn new(
        request_id: RequestId,
        crop: Arc<RgbaFrame>,
        blocks: Vec<ScreenTextBlock>,
        context: SourceContext,
        created_unix_ms: u64,
        expires_unix_ms: u64,
    ) -> Result<Self, DocumentError> {
        if blocks.is_empty() {
            return Err(DocumentError::EmptyDocument);
        }
        let mut reading_order = Vec::with_capacity(blocks.len());
        let mut states = HashMap::with_capacity(blocks.len());
        for mut block in blocks {
            if block.block_id.as_str().trim().is_empty() {
                return Err(DocumentError::EmptyBlockId);
            }
            if states.contains_key(&block.block_id) {
                return Err(DocumentError::DuplicateBlockId);
            }
            if block.bounds.width == 0 || block.bounds.height == 0 {
                return Err(DocumentError::InvalidBlockBounds);
            }
            if block.fragments.is_empty() {
                block.fragments.push(block.bounds);
            }
            if block.fragments.iter().any(|fragment| {
                fragment.width == 0
                    || fragment.height == 0
                    || !physical_rect_contains(block.bounds, *fragment)
            }) {
                return Err(DocumentError::InvalidBlockBounds);
            }
            if block.quad.is_some_and(|quad| !quad.is_within(block.bounds))
                || (!block.fragment_quads.is_empty()
                    && (block.fragment_quads.len() != block.fragments.len()
                        || block
                            .fragment_quads
                            .iter()
                            .zip(&block.fragments)
                            .any(|(quad, bounds)| !quad.is_within(*bounds))))
            {
                return Err(DocumentError::InvalidBlockBounds);
            }
            reading_order.push(block.block_id.clone());
            states.insert(
                block.block_id,
                ScreenBlockState {
                    source: block.source_text,
                    bounds: block.bounds,
                    fragments: block.fragments,
                    quad: block.quad,
                    fragment_quads: block.fragment_quads,
                    confidence_milli: block.confidence_milli,
                    ocr_readings_disagree: block.ocr_readings_disagree,
                    machine: None,
                    user_edit: None,
                    warnings: Vec::new(),
                },
            );
        }
        let crop_rect = crop.rect;
        Ok(Self {
            request_id,
            capture_id: request_id,
            revision: 0,
            machine_base_revision: 0,
            machine_applied: false,
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            retry_blocks: None,
            crop: Some(crop),
            crop_rect,
            reading_order,
            blocks: states,
            context,
            created_unix_ms,
            expires_unix_ms,
        })
    }

    pub(crate) fn restore(persisted: PersistedScreenResult) -> Result<Self, DocumentError> {
        let mut document = Self::new(
            persisted.request_id,
            persisted.crop,
            persisted.blocks,
            persisted.context,
            persisted.created_unix_ms,
            persisted.expires_unix_ms,
        )?;
        if !persisted.translations.is_empty() {
            document.apply_machine_blocks(persisted.request_id, 0, persisted.translations)?;
            document.route_capabilities = persisted.route_capabilities;
            document.unavailable_provider = persisted.unavailable_provider;
        } else {
            document.retain_interrupted_translation(None)?;
        }
        document.revision = document.revision.max(persisted.revision);
        document.source_uncertain = persisted.source_uncertain;
        Ok(document)
    }

    pub(crate) fn set_source_uncertain(&mut self, uncertain: bool) {
        self.source_uncertain = uncertain;
    }

    pub(crate) fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub(crate) fn capture_id(&self) -> RequestId {
        self.capture_id
    }

    pub(crate) fn capture_order(&self) -> (u64, String) {
        (self.created_unix_ms, self.capture_id.to_string())
    }

    pub(crate) fn has_pixels_at(&self, now_unix_ms: u64) -> bool {
        self.has_pixels() && self.expires_unix_ms > now_unix_ms
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn retry(
        &self,
        request_id: RequestId,
        expected_revision: u64,
        now_unix_ms: u64,
    ) -> Result<Self, DocumentError> {
        if expected_revision != self.revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if !self.has_pixels_at(now_unix_ms) {
            return Err(DocumentError::PixelsExpired);
        }
        self.result_snapshot()?;
        let retry_blocks: HashSet<_> = self
            .blocks
            .iter()
            .filter(|(_, block)| !block.is_safe_for_copy())
            .map(|(id, _)| id.clone())
            .collect();
        if !self.machine_applied || retry_blocks.is_empty() {
            return Err(DocumentError::RetryUnavailable);
        }
        let mut retried = self.clone();
        retried.request_id = request_id;
        retried.revision = self.revision.saturating_add(1);
        retried.machine_base_revision = retried.revision;
        retried.machine_applied = false;
        retried.route_capabilities = None;
        retried.unavailable_provider = None;
        retried.retry_blocks = Some(retry_blocks);
        Ok(retried)
    }

    pub(crate) fn retranslate(
        &self,
        request_id: RequestId,
        expected_revision: u64,
        now_unix_ms: u64,
    ) -> Result<Self, DocumentError> {
        if expected_revision != self.revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if !self.has_pixels_at(now_unix_ms) {
            return Err(DocumentError::PixelsExpired);
        }
        self.result_snapshot()?;
        let crop = self.crop.as_ref().ok_or(DocumentError::PixelsExpired)?;
        // A different language gets its own saved result. Reuse the actual
        // pixels and expiry without overwriting translations or edits saved
        // in the previous language.
        Self::new(
            request_id,
            Arc::clone(crop),
            self.source_blocks(),
            self.context.clone(),
            now_unix_ms.max(self.created_unix_ms),
            self.expires_unix_ms,
        )
    }

    pub(crate) fn ocr_split_boundaries(&self, block_id: &ScreenBlockId) -> Vec<OcrSplitBoundary> {
        if self.blocks.len() >= rust_protocol::MAX_SCREEN_BLOCKS {
            return Vec::new();
        }
        let cuts = self
            .blocks
            .get(block_id)
            .and_then(split_boundaries)
            .unwrap_or_default();
        let pixels = PhysicalRect {
            x: 0,
            y: 0,
            ..self.crop_rect
        };
        if cuts.len() > 1
            && cuts.iter().any(|c| {
                !physical_rect_contains(pixels, c.before)
                    || !physical_rect_contains(pixels, c.after)
            })
        {
            return Vec::new();
        }
        cuts
    }

    pub(crate) fn can_merge_ocr_block(&self, block_id: &ScreenBlockId) -> bool {
        self.ocr_merge_regions(block_id).is_some()
    }

    pub(crate) fn retry_after_ocr_edit(
        &self,
        next_request_id: RequestId,
        expected_revision: u64,
        block_id: &ScreenBlockId,
        edit: OcrBlockEdit,
    ) -> Result<Self, DocumentError> {
        if expected_revision != self.revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if self.crop.is_none() {
            return Err(DocumentError::PixelsExpired);
        }
        self.result_snapshot()?;
        let before = self
            .blocks
            .get(block_id)
            .ok_or(DocumentError::UnknownBlockId)?;
        let mut edited = self.clone();
        let mut requested = HashSet::from([block_id.clone()]);
        match edit {
            OcrBlockEdit::Replace(source) => {
                let state = edited
                    .blocks
                    .get_mut(block_id)
                    .ok_or(DocumentError::UnknownBlockId)?;
                state.source = source;
                state.ocr_readings_disagree = false;
            }
            OcrBlockEdit::Split {
                first,
                second,
                cut_fragment,
            } => {
                let split = self
                    .ocr_split_boundaries(block_id)
                    .into_iter()
                    .find(|boundary| boundary.cut_fragment == cut_fragment)
                    .map(|boundary| boundary.cut_fragment)
                    .ok_or(DocumentError::InvalidOcrEdit)?;
                let second_id = ScreenBlockId::from(format!("ocr-split-{next_request_id}"));
                let mut left = before.clone();
                let mut right = before.clone();
                left.source = first;
                right.source = second;
                right.fragments = left.fragments.split_off(split);
                if !left.fragment_quads.is_empty() {
                    right.fragment_quads = left.fragment_quads.split_off(split);
                }
                for block in [&mut left, &mut right] {
                    block.ocr_readings_disagree = false;
                    block.bounds =
                        fragment_bounds(&block.fragments).ok_or(DocumentError::InvalidOcrEdit)?;
                    block.quad = if block.fragment_quads.len() == 1 {
                        Some(block.fragment_quads[0])
                    } else {
                        None
                    };
                }
                let index = edited
                    .reading_order
                    .iter()
                    .position(|id| id == block_id)
                    .ok_or(DocumentError::UnknownBlockId)?;
                edited.reading_order.insert(index + 1, second_id.clone());
                edited.blocks.insert(block_id.clone(), left);
                edited.blocks.insert(second_id.clone(), right);
                requested.insert(second_id);
            }
            OcrBlockEdit::MergeNext => {
                let (next_id, bounds) = self
                    .ocr_merge_regions(block_id)
                    .ok_or(DocumentError::InvalidOcrEdit)?;
                let next = edited
                    .blocks
                    .remove(next_id)
                    .ok_or(DocumentError::UnknownBlockId)?;
                let state = edited
                    .blocks
                    .get_mut(block_id)
                    .ok_or(DocumentError::UnknownBlockId)?;
                state.source.push(' ');
                state.source.push_str(&next.source);
                state.bounds = bounds;
                state.quad = None;
                state.fragments.extend(next.fragments);
                state.fragment_quads.extend(next.fragment_quads);
                state.confidence_milli = state.confidence_milli.min(next.confidence_milli);
                state.ocr_readings_disagree |= next.ocr_readings_disagree;
                edited.reading_order.retain(|id| id != next_id);
            }
        }
        for id in &requested {
            let block = edited
                .blocks
                .get_mut(id)
                .ok_or(DocumentError::UnknownBlockId)?;
            if block.source.trim().is_empty()
                || block.source.len() > rust_protocol::MAX_SCREEN_BLOCK_TEXT_BYTES
            {
                return Err(DocumentError::InvalidOcrEdit);
            }
            block.machine = None;
            block.user_edit = None;
            block.refresh_warnings();
        }
        edited.request_id = next_request_id;
        edited.revision = self.revision.saturating_add(1);
        edited.machine_base_revision = edited.revision;
        edited.machine_applied = false;
        edited.route_capabilities = None;
        edited.unavailable_provider = None;
        edited.retry_blocks = Some(requested);
        if edited.context.nearby_text.is_some() {
            let source = edited.source_text();
            edited.context = crate::source_context::ContextCollector::attach_nearby_text(
                edited.context,
                &source,
            );
        }
        Ok(edited)
    }

    fn ocr_merge_regions(
        &self,
        block_id: &ScreenBlockId,
    ) -> Option<(&ScreenBlockId, PhysicalRect)> {
        let index = self.reading_order.iter().position(|id| id == block_id)?;
        let next_id = self.reading_order.get(index + 1)?;
        let first = self.blocks.get(block_id)?;
        let next = self.blocks.get(next_id)?;
        if first.fragment_quads.is_empty() != next.fragment_quads.is_empty()
            || !adjacent_ocr_regions(first.bounds, next.bounds)
        {
            return None;
        }
        let bounds = fragment_bounds(&[first.bounds, next.bounds])?;
        // A merge must not newly enclose a third source region. OCR padding
        // can already put a separate inline label inside either input box.
        if self.blocks.iter().any(|(id, block)| {
            id != block_id
                && id != next_id
                && contains_rect_center(bounds, block.bounds)
                && !contains_rect_center(first.bounds, block.bounds)
                && !contains_rect_center(next.bounds, block.bounds)
        }) {
            return None;
        }
        Some((next_id, bounds))
    }

    pub(crate) fn crop_rect(&self) -> PhysicalRect {
        self.crop_rect
    }

    pub(crate) fn has_pixels(&self) -> bool {
        self.crop.is_some()
    }

    pub(crate) fn can_retry(&self) -> bool {
        self.has_pixels()
            && self.machine_applied
            && self.blocks.values().any(|block| !block.is_safe_for_copy())
    }

    pub(crate) fn is_unchanged_numeric(&self, block_id: &ScreenBlockId, text: &str) -> bool {
        self.blocks
            .get(block_id)
            .is_some_and(|block| block.is_unchanged_numeric(text))
    }

    pub(crate) fn has_translation_requiring_direction(&self) -> bool {
        self.blocks.values().any(|block| {
            block.user_edit.is_some()
                || (block.is_safe_for_copy()
                    && block
                        .effective_translation()
                        .is_some_and(|text| !block.is_unchanged_numeric(text)))
        })
    }

    pub(crate) fn has_requested_block(&self, block_id: &ScreenBlockId) -> bool {
        self.blocks.contains_key(block_id)
            && self
                .retry_blocks
                .as_ref()
                .is_none_or(|requested| requested.contains(block_id))
    }

    pub(crate) fn mark_provider_unavailable(&mut self, provider: ScreenUnavailableProvider) {
        if self.can_retry() {
            self.unavailable_provider = Some(provider);
        }
    }

    pub(crate) fn block(&self, block_id: &ScreenBlockId) -> Option<&ScreenBlockState> {
        self.blocks.get(block_id)
    }

    pub(crate) fn source_blocks(&self) -> Vec<ScreenTextBlock> {
        self.reading_order
            .iter()
            .filter_map(|block_id| {
                let state = self.blocks.get(block_id)?;
                Some(ScreenTextBlock {
                    quad: state.quad,
                    fragment_quads: state.fragment_quads.clone(),
                    block_id: block_id.clone(),
                    source_text: state.source.clone(),
                    bounds: state.bounds,
                    fragments: state.fragments.clone(),
                    confidence_milli: state.confidence_milli,
                    ocr_readings_disagree: state.ocr_readings_disagree,
                })
            })
            .collect()
    }

    pub(crate) fn machine_input_blocks(&self) -> Vec<ScreenTextBlock> {
        self.source_blocks()
            .into_iter()
            .filter(|block| self.has_requested_block(&block.block_id))
            .collect()
    }

    pub(crate) fn retain_interrupted_translation(
        &mut self,
        partials: Option<&HashMap<ScreenBlockId, String>>,
    ) -> Result<bool, DocumentError> {
        if self.machine_applied {
            return Ok(false);
        }
        let results = self
            .reading_order
            .iter()
            .filter(|block_id| self.has_requested_block(block_id))
            .map(|block_id| {
                if let Some(text) = partials.and_then(|partial| partial.get(block_id)) {
                    return TranslatedScreenBlock {
                        block_id: block_id.clone(),
                        translated_text: text.clone(),
                        completion: BlockCompletion::Completed,
                        failure_message: None,
                    };
                }
                self.blocks
                    .get(block_id)
                    .and_then(|state| state.machine.clone())
                    .unwrap_or_else(|| TranslatedScreenBlock {
                        block_id: block_id.clone(),
                        translated_text: String::new(),
                        completion: BlockCompletion::Failed,
                        failure_message: None,
                    })
            })
            .collect();
        self.apply_machine_blocks(self.request_id, self.machine_base_revision, results)?;
        Ok(true)
    }

    pub(crate) fn source_text(&self) -> String {
        self.reading_order
            .iter()
            .filter_map(|block_id| self.blocks.get(block_id).map(|block| block.source.as_str()))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub(crate) fn effective_translation(&self, block_id: &ScreenBlockId) -> Option<&str> {
        self.blocks.get(block_id)?.effective_translation()
    }

    pub(crate) fn copy_text(&self) -> Result<String, DocumentError> {
        let mut translations = Vec::with_capacity(self.reading_order.len());
        for block_id in &self.reading_order {
            let block = self
                .blocks
                .get(block_id)
                .ok_or(DocumentError::UnknownBlockId)?;
            if !block.is_safe_for_copy() {
                return Err(DocumentError::IncompleteBlock);
            }
            translations.push(
                block
                    .effective_translation()
                    .ok_or(DocumentError::IncompleteBlock)?,
            );
        }
        Ok(translations.join("\n\n"))
    }

    pub(crate) fn apply_reported_blocks(
        &mut self,
        request_id: RequestId,
        base_revision: u64,
        blocks: Vec<TranslatedScreenBlock>,
        capabilities: TranslationBackendCapabilities,
    ) -> Result<(), DocumentError> {
        // The worker also reports limited capabilities when it merely copied
        // numbers or already translated text, before selecting any engine.
        let route_known = capabilities != TranslationBackendCapabilities::limited()
            || blocks.iter().any(|row| {
                row.completion != BlockCompletion::Completed
                    || self
                        .blocks
                        .get(&row.block_id)
                        .is_some_and(|block| block.source != row.translated_text)
            });
        self.apply_machine_blocks(request_id, base_revision, blocks)?;
        self.route_capabilities = route_known.then_some(capabilities);
        Ok(())
    }

    pub(crate) fn apply_machine_blocks(
        &mut self,
        request_id: RequestId,
        base_revision: u64,
        translated: Vec<TranslatedScreenBlock>,
    ) -> Result<(), DocumentError> {
        if request_id != self.request_id {
            return Err(DocumentError::RequestMismatch);
        }
        if base_revision != self.machine_base_revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if self.machine_applied {
            return Err(DocumentError::MachineResultAlreadyApplied);
        }
        let expected = self
            .retry_blocks
            .as_ref()
            .map_or(self.blocks.len(), HashSet::len);
        if translated.len() < expected {
            return Err(DocumentError::MissingBlockId);
        }
        let mut by_id = HashMap::with_capacity(translated.len());
        for block in translated {
            if !self.has_requested_block(&block.block_id) {
                return Err(DocumentError::UnknownBlockId);
            }
            if by_id.insert(block.block_id.clone(), block).is_some() {
                return Err(DocumentError::DuplicateBlockId);
            }
        }
        if by_id.len() != expected {
            return Err(DocumentError::MissingBlockId);
        }
        for (block_id, machine) in by_id {
            let state = self
                .blocks
                .get_mut(&block_id)
                .ok_or(DocumentError::UnknownBlockId)?;
            state.machine = Some(machine);
            state.refresh_warnings();
        }
        self.machine_applied = true;
        self.unavailable_provider = None;
        self.retry_blocks = None;
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub(crate) fn save_user_edit(
        &mut self,
        block_id: &ScreenBlockId,
        expected_revision: u64,
        edit: UserTranslationEdit,
    ) -> Result<(), DocumentError> {
        if expected_revision != self.revision {
            return Err(DocumentError::RevisionMismatch);
        }
        if edit.text.trim().is_empty() {
            return Err(DocumentError::EmptyUserEdit);
        }
        let block = self
            .blocks
            .get_mut(block_id)
            .ok_or(DocumentError::UnknownBlockId)?;
        block.user_edit = Some(edit);
        block.refresh_warnings();
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub(crate) fn expire_pixels(&mut self, now_unix_ms: u64) -> Option<Arc<RgbaFrame>> {
        (now_unix_ms >= self.expires_unix_ms)
            .then(|| self.crop.take())
            .flatten()
    }

    pub(crate) fn result_snapshot(&self) -> Result<ScreenResultSnapshot, DocumentError> {
        self.snapshot_with_partials(None)
    }

    pub(crate) fn partial_snapshot(
        &self,
        partials: &HashMap<ScreenBlockId, String>,
    ) -> Result<ScreenResultSnapshot, DocumentError> {
        self.snapshot_with_partials(Some(partials))
    }

    fn snapshot_with_partials(
        &self,
        partials: Option<&HashMap<ScreenBlockId, String>>,
    ) -> Result<ScreenResultSnapshot, DocumentError> {
        let mut blocks = Vec::with_capacity(self.reading_order.len());
        for block_id in &self.reading_order {
            let state = self
                .blocks
                .get(block_id)
                .ok_or(DocumentError::UnknownBlockId)?;
            let partial = partials.and_then(|partials| partials.get(block_id));
            let (completion, failure_message) = if state.user_edit.is_some() || partial.is_some() {
                (BlockCompletion::Completed, None)
            } else if let Some(machine) = state.machine.as_ref() {
                (machine.completion, machine.failure_message.clone())
            } else if partials.is_some() {
                // A display-only pending row: the busy view retains its source
                // pixels and suppresses failure markers. Never persisted or
                // committed as a machine result.
                (BlockCompletion::Failed, None)
            } else {
                return Err(DocumentError::IncompleteBlock);
            };
            blocks.push(ScreenResultBlockSnapshot {
                quad: state.quad,
                fragment_quads: state.fragment_quads.clone(),
                block_id: block_id.clone(),
                source: state.source.clone(),
                translation: state
                    .user_edit
                    .as_ref()
                    .map(|edit| edit.text.as_str())
                    .or_else(|| partial.map(String::as_str))
                    .or_else(|| {
                        state
                            .machine
                            .as_ref()
                            .map(|machine| machine.translated_text.as_str())
                    })
                    .or_else(|| partials.map(|_| ""))
                    .ok_or(DocumentError::IncompleteBlock)?
                    .to_owned(),
                completion,
                failure_message,
                bounds: state.bounds,
                fragments: state.fragments.clone(),
                confidence_milli: state.confidence_milli,
                ocr_readings_disagree: state.ocr_readings_disagree,
            });
        }
        Ok(ScreenResultSnapshot {
            request_id: self.request_id,
            capture_id: self.capture_id,
            revision: self.revision,
            source_uncertain: self.source_uncertain,
            route_capabilities: self.route_capabilities,
            unavailable_provider: self.unavailable_provider.filter(|_| self.can_retry()),
            crop: self.crop.clone(),
            crop_rect: self.crop_rect,
            blocks,
            context: self.context.clone(),
            created_unix_ms: self.created_unix_ms,
            expires_unix_ms: self.expires_unix_ms,
        })
    }
}

fn rect_edges(rect: PhysicalRect) -> (i64, i64, i64, i64) {
    let x = i64::from(rect.x);
    let y = i64::from(rect.y);
    (x, y, x + i64::from(rect.width), y + i64::from(rect.height))
}

fn fragment_bounds(fragments: &[PhysicalRect]) -> Option<PhysicalRect> {
    let (mut left, mut top, mut right, mut bottom) = rect_edges(*fragments.first()?);
    for &fragment in &fragments[1..] {
        let (x, y, r, b) = rect_edges(fragment);
        left = left.min(x);
        top = top.min(y);
        right = right.max(r);
        bottom = bottom.max(b);
    }
    Some(PhysicalRect {
        x: i32::try_from(left).ok()?,
        y: i32::try_from(top).ok()?,
        width: u32::try_from(right - left).ok()?,
        height: u32::try_from(bottom - top).ok()?,
    })
}

fn contains_rect_center(container: PhysicalRect, rect: PhysicalRect) -> bool {
    let (left, top, right, bottom) = rect_edges(container);
    let (x, y, r, b) = rect_edges(rect);
    left * 2 <= x + r && x + r < right * 2 && top * 2 <= y + b && y + b < bottom * 2
}

fn adjacent_ocr_regions(first: PhysicalRect, second: PhysicalRect) -> bool {
    let (x, y, right, bottom) = rect_edges(first);
    let (next_x, next_y, next_right, next_bottom) = rect_edges(second);
    let x_shared = right.min(next_right) - x.max(next_x);
    let y_shared = bottom.min(next_bottom) - y.max(next_y);
    let height = i64::from(first.height.min(second.height));
    let width = i64::from(first.width.min(second.width));
    if y_shared * 2 >= height {
        // Side-by-side pieces, including overlapping padding from OCR.
        x_shared >= -height && x_shared * 2 < width
    } else {
        // Consecutive baselines aligned in the same column.
        next_y > y && next_y - bottom <= height && x_shared * 2 >= width
    }
}

fn split_boundaries(block: &ScreenBlockState) -> Option<Vec<OcrSplitBoundary>> {
    let fragments = block.fragments.as_slice();
    if let [first, second] = fragments
        && adjacent_ocr_regions(*first, *second)
    {
        return Some(vec![OcrSplitBoundary {
            cut_fragment: 1,
            before: *first,
            after: *second,
        }]);
    }
    if fragments.len() < 2 {
        return None;
    }
    let geometry = split_reading_geometry(block)?;
    let same_row = |a, b| {
        let (_, y, _, bottom) = rect_edges(a);
        let (_, next_y, _, next_bottom) = rect_edges(b);
        let overlap = bottom.min(next_bottom) - y.max(next_y);
        overlap * 2 >= i64::from(a.height.min(b.height))
    };
    let mut rows = Vec::new();
    let mut start = 0;
    for end in 1..=geometry.len() {
        if end < geometry.len() && same_row(geometry[end - 1], geometry[end]) {
            continue;
        }
        let mut horizontal = geometry[start..end].to_vec();
        horizontal.sort_by_key(|rect| rect.x);
        if horizontal
            .iter()
            .any(|&rect| !same_row(geometry[start], rect))
            || horizontal
                .windows(2)
                .any(|p| !adjacent_ocr_regions(p[0], p[1]))
        {
            return None;
        }
        rows.push((
            start,
            fragment_bounds(&horizontal)?,
            fragment_bounds(&fragments[start..end])?,
        ));
        start = end;
    }
    let mut boundaries = Vec::new();
    for pair in rows.windows(2) {
        let (_, upper, before) = pair[0];
        let (cut_fragment, lower, after) = pair[1];
        if same_row(upper, lower) || lower.y <= upper.y || !adjacent_ocr_regions(upper, lower) {
            return None;
        }
        if rows.len() > 2 {
            let (x1, _, r1, _) = rect_edges(upper);
            let (x2, _, r2, _) = rect_edges(lower);
            let shift = (x1 - x2)
                .abs()
                .min((r1 - r2).abs())
                .min((x1 + r1 - x2 - r2).abs() / 2);
            if shift > i64::from(upper.height.min(lower.height)) {
                return None;
            }
        }
        boundaries.push(OcrSplitBoundary {
            cut_fragment,
            before,
            after,
        });
    }
    Some(boundaries)
}

// Group in the reading direction, but always cut and show the original physical fragments.
fn split_reading_geometry(block: &ScreenBlockState) -> Option<Vec<PhysicalRect>> {
    let Some(first) = block.fragment_quads.first() else {
        return Some(block.fragments.clone());
    };
    let axis = |quad: &PhysicalQuad| {
        let [a, b, c, d] = quad.points;
        let x = f64::from(b.x) - f64::from(a.x) + f64::from(c.x) - f64::from(d.x);
        let y = f64::from(b.y) - f64::from(a.y) + f64::from(c.y) - f64::from(d.y);
        let length = x.hypot(y);
        (x / length, y / length)
    };
    let (ux, uy) = axis(first);
    block
        .fragment_quads
        .iter()
        .map(|quad| {
            let (vx, vy) = axis(quad);
            let alignment = ux * vx + uy * vy;
            if !alignment.is_finite() || alignment < 5_f64.to_radians().cos() {
                return None;
            }
            let project = |dx: f64, dy: f64| {
                let points = quad.points.map(|p| {
                    let x = f64::from(p.x) - f64::from(first.points[0].x);
                    let y = f64::from(p.y) - f64::from(first.points[0].y);
                    (x * dx + y * dy).round() as i64
                });
                let start = points.iter().min().copied()?;
                let extent = u32::try_from(points.iter().max().copied()? - start).ok()?;
                (extent > 0).then_some((i32::try_from(start).ok()?, extent))
            };
            let (x, width) = project(ux, uy)?;
            let (y, height) = project(-uy, ux)?;
            Some(PhysicalRect {
                x,
                y,
                width,
                height,
            })
        })
        .collect()
}

fn physical_rect_contains(outer: PhysicalRect, inner: PhysicalRect) -> bool {
    let outer_left = i64::from(outer.x);
    let outer_top = i64::from(outer.y);
    let outer_right = outer_left.saturating_add(i64::from(outer.width));
    let outer_bottom = outer_top.saturating_add(i64::from(outer.height));
    let inner_left = i64::from(inner.x);
    let inner_top = i64::from(inner.y);
    let inner_right = inner_left.saturating_add(i64::from(inner.width));
    let inner_bottom = inner_top.saturating_add(i64::from(inner.height));
    inner_left >= outer_left
        && inner_top >= outer_top
        && inner_right <= outer_right
        && inner_bottom <= outer_bottom
}

fn preservation_warnings(source: &str, translation: &str) -> Vec<PreservationWarning> {
    let mut warnings = Vec::new();
    for (kind, expected, actual) in [
        (
            PreservationKind::Number,
            number_tokens(source),
            number_tokens(translation),
        ),
        (
            PreservationKind::Url,
            url_tokens(source),
            url_tokens(translation),
        ),
        (
            PreservationKind::Placeholder,
            placeholder_tokens(source),
            placeholder_tokens(translation),
        ),
        (
            PreservationKind::ProtectedSymbol,
            protected_symbol_tokens(source),
            protected_symbol_tokens(translation),
        ),
    ] {
        let actual_counts = actual.into_iter().fold(
            std::collections::HashMap::<String, usize>::new(),
            |mut counts, token| {
                *counts.entry(token).or_default() += 1;
                counts
            },
        );
        let mut expected_counts = std::collections::HashMap::<String, usize>::new();
        for token in expected {
            let count = expected_counts.entry(token.clone()).or_default();
            *count += 1;
            if *count > actual_counts.get(&token).copied().unwrap_or_default()
                && !warnings.iter().any(|warning: &PreservationWarning| {
                    warning.kind == kind && warning.token == token
                })
            {
                warnings.push(PreservationWarning { kind, token });
            }
        }
    }
    warnings
}

fn number_tokens(text: &str) -> Vec<String> {
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let (start, character) = chars[index];
        let signed_number = matches!(character, '+' | '-')
            && chars
                .get(index + 1)
                .is_some_and(|(_, next)| next.is_ascii_digit())
            && index
                .checked_sub(1)
                .and_then(|previous| chars.get(previous))
                .is_none_or(|(_, previous)| !previous.is_alphanumeric() && *previous != '_');
        if !character.is_ascii_digit() && !signed_number {
            index += 1;
            continue;
        }
        let mut end = start + character.len_utf8();
        index += 1;
        while index < chars.len() {
            let (byte, next) = chars[index];
            let numeric_separator = matches!(next, '.' | ',' | ':' | '-' | '/')
                && chars
                    .get(index + 1)
                    .is_some_and(|(_, following)| following.is_ascii_digit())
                && !(next == ','
                    && rust_app_core::text_values::named_month_date_comma(text, start, byte));
            if next.is_ascii_digit() || numeric_separator || next == '%' {
                end = byte + next.len_utf8();
                index += 1;
                if next == '%' {
                    break;
                }
            } else {
                break;
            }
        }
        tokens.push(text[start..end].to_owned());
    }
    tokens
}

fn url_tokens(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|token| token.trim_matches(|character: char| ",.;:!?()[]{}\"'".contains(character)))
        .filter(|token| token.starts_with("https://") || token.starts_with("http://"))
        .map(str::to_owned)
        .collect()
}

fn placeholder_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cursor = 0;
    while let Some(start) = text[cursor..].find('{') {
        let start = cursor + start;
        let Some(end) = text[start + 1..].find('}') else {
            break;
        };
        let end = start + 1 + end;
        tokens.push(text[start..=end].to_owned());
        cursor = end + 1;
    }
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(1) {
        if bytes[index] == b'%' && bytes[index + 1].is_ascii_alphabetic() {
            tokens.push(text[index..index + 2].to_owned());
        }
    }
    tokens
}

fn protected_symbol_tokens(text: &str) -> Vec<String> {
    text.chars()
        .filter(|character| matches!(character, '©' | '®' | '™'))
        .map(|character| character.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rust_ocr_engine::ReconstructedElement;
    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::{
        BlockCompletion, PhysicalQuad, PhysicalRect, RequestId, ScreenBlockId, ScreenTextBlock,
        SourceContext, TranslatedScreenBlock,
    };

    use super::{
        DocumentError, OcrBlockEdit, PersistedScreenResult, PreservationKind,
        ScreenTranslationDocument, UserTranslationEdit, preservation_warnings,
        screen_blocks_from_ocr,
    };

    fn block(id: &str, source: &str, confidence_milli: u16) -> ScreenTextBlock {
        ScreenTextBlock {
            quad: None,
            fragment_quads: Vec::new(),
            block_id: ScreenBlockId::from(id),
            source_text: source.to_owned(),
            bounds: PhysicalRect {
                x: -20,
                y: 10,
                width: 240,
                height: 32,
            },
            fragments: Vec::new(),
            confidence_milli,
            ocr_readings_disagree: false,
        }
    }

    fn translated(id: &str, text: &str) -> TranslatedScreenBlock {
        TranslatedScreenBlock {
            block_id: ScreenBlockId::from(id),
            translated_text: text.to_owned(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }
    }

    fn crop() -> Arc<RgbaFrame> {
        Arc::new(
            RgbaFrame::try_new(
                PhysicalRect {
                    x: -20,
                    y: 10,
                    width: 2,
                    height: 1,
                },
                8,
                vec![1, 2, 3, 255, 4, 5, 6, 255],
            )
            .unwrap(),
        )
    }

    fn document() -> ScreenTranslationDocument {
        ScreenTranslationDocument::new(
            RequestId::new(),
            crop(),
            vec![block("a", "Damage 25", 980), block("b", "Cooldown", 610)],
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap()
    }

    #[test]
    fn editing_an_unchanged_numeric_machine_row_requires_a_language_direction() {
        let id = RequestId::new();
        let block_id = ScreenBlockId::from("number");
        let mut doc = ScreenTranslationDocument::new(
            id,
            crop(),
            vec![block("number", "+25 %", 990)],
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap();
        doc.apply_machine_blocks(id, 0, vec![translated("number", "+25 %")])
            .unwrap();
        assert!(doc.is_unchanged_numeric(&block_id, "+25 %"));
        assert!(!doc.is_unchanged_numeric(&block_id, "+25%"));
        assert!(!doc.is_unchanged_numeric(&ScreenBlockId::from("missing"), "+25 %"));
        assert!(!doc.has_translation_requiring_direction());
        doc.save_user_edit(&block_id, doc.revision(), UserTranslationEdit::new("+25 %"))
            .unwrap();
        assert!(doc.has_translation_requiring_direction());
    }

    #[test]
    fn correcting_one_ocr_row_restarts_only_that_row_without_losing_other_edits() {
        let old_id = RequestId::new();
        let mut old = ScreenTranslationDocument::restore(PersistedScreenResult {
            source_uncertain: false,
            request_id: old_id,
            route_capabilities: None,
            unavailable_provider: None,
            crop: crop(),
            blocks: vec![
                ScreenTextBlock {
                    ocr_readings_disagree: true,
                    ..block("a", "Ul 25", 920)
                },
                ScreenTextBlock {
                    ocr_readings_disagree: true,
                    ..block("b", "Cooldown", 910)
                },
            ],
            translations: vec![translated("a", "Ул 25"), translated("b", "Перезарядка")],
            context: SourceContext {
                nearby_text: Some("Ul 25\nCooldown".into()),
                ..SourceContext::default()
            },
            revision: 3,
            created_unix_ms: 1_000,
            expires_unix_ms: 2_000,
        })
        .unwrap();
        let first = ScreenBlockId::from("a");
        let other = ScreenBlockId::from("b");
        old.save_user_edit(&other, 3, UserTranslationEdit::new("Ручное значение"))
            .unwrap();
        let next_id = RequestId::new();
        let mut updated = old
            .retry_after_ocr_edit(next_id, 4, &first, OcrBlockEdit::Replace("UI 25".into()))
            .unwrap();
        assert_eq!(updated.capture_id(), old_id);
        assert_eq!(updated.revision(), 5);
        assert_eq!(updated.machine_input_blocks()[0].source_text, "UI 25");
        assert!(!updated.machine_input_blocks()[0].ocr_readings_disagree);
        assert!(updated.block(&other).unwrap().ocr_readings_disagree);
        assert!(old.block(&first).unwrap().ocr_readings_disagree);
        assert_eq!(updated.machine_input_blocks().len(), 1);
        assert_eq!(
            updated.effective_translation(&other),
            Some("Ручное значение")
        );
        assert_eq!(old.block(&first).unwrap().source, "Ul 25");
        assert!(
            updated
                .context
                .nearby_text
                .as_ref()
                .unwrap()
                .contains("UI 25")
        );
        assert_eq!(
            updated.apply_machine_blocks(old_id, 4, vec![translated("a", "old")]),
            Err(DocumentError::RequestMismatch)
        );
        updated
            .apply_machine_blocks(next_id, 5, vec![translated("a", "Интерфейс 25")])
            .unwrap();
        assert_eq!(
            updated.copy_text().unwrap(),
            "Интерфейс 25\n\nРучное значение"
        );
    }

    #[test]
    fn four_line_review_splits_only_the_selected_geometry_and_preserves_the_link() {
        let rect = |x, y, width, height| PhysicalRect {
            x,
            y,
            width,
            height,
        };
        let fragments = [
            rect(14, 94, 393, 18),
            rect(14, 110, 403, 18),
            rect(15, 128, 398, 15),
            rect(14, 141, 330, 20),
        ];
        let first = "Software is downloaded through a QR code. The software UI is basic and isn't intuitive, however, the instructions that come with";
        let second = "the device will help. This thing is AMAZING! I copied the .exe file to my work computer (scanned it for viruses before d";
        let quads = [
            [(14, 94), (407, 94), (407, 112), (14, 112)],
            [(14, 110), (417, 110), (417, 128), (14, 128)],
            [(15, 128), (413, 128), (413, 143), (15, 143)],
            [(14, 142), (344, 141), (344, 160), (14, 161)],
        ]
        .map(|points| rust_protocol::PhysicalQuad {
            points: points.map(|(x, y)| rust_protocol::PhysicalPoint { x, y }),
        });
        let review = ScreenTextBlock {
            bounds: super::fragment_bounds(&fragments).unwrap(),
            fragments: fragments.to_vec(),
            fragment_quads: quads.to_vec(),
            ..block("review", &format!("{first} {second}"), 990)
        };
        let link = ScreenTextBlock {
            bounds: rect(344, 141, 83, 19),
            ..block("link", "Читать ещё", 990)
        };
        let id = RequestId::new();
        let frame = Arc::new(
            RgbaFrame::try_new(rect(970, 1000, 439, 222), 439 * 4, vec![255; 439 * 222 * 4])
                .unwrap(),
        );
        let mut doc = ScreenTranslationDocument::new(
            id,
            frame,
            vec![review, link],
            SourceContext::default(),
            100,
            200,
        )
        .unwrap();
        doc.apply_machine_blocks(
            id,
            0,
            vec![
                translated("review", "Отзыв"),
                translated("link", "Читать ещё"),
            ],
        )
        .unwrap();
        let review_id = ScreenBlockId::from("review");
        let boundaries = doc.ocr_split_boundaries(&review_id);
        assert_eq!(
            boundaries
                .iter()
                .map(|cut| cut.cut_fragment)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            (boundaries[1].before, boundaries[1].after),
            (fragments[1], fragments[2])
        );
        let split = |revision, cut_fragment| {
            doc.retry_after_ocr_edit(
                RequestId::new(),
                revision,
                &review_id,
                OcrBlockEdit::Split {
                    first: first.into(),
                    second: second.into(),
                    cut_fragment,
                },
            )
        };
        assert_eq!(split(0, 2).unwrap_err(), DocumentError::RevisionMismatch);
        assert_eq!(
            split(doc.revision(), 4).unwrap_err(),
            DocumentError::InvalidOcrEdit
        );
        let mut next = split(doc.revision(), 2).unwrap();
        let rows = next.machine_input_blocks();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].fragments, fragments[..2]);
        assert_eq!(rows[1].fragments, fragments[2..]);
        assert_eq!(rows[0].fragment_quads, quads[..2]);
        assert_eq!(rows[1].fragment_quads, quads[2..]);
        assert_eq!(rows[0].source_text, first);
        assert_eq!(rows[1].source_text, second);
        next.apply_machine_blocks(
            next.request_id(),
            next.revision(),
            vec![
                translated(rows[0].block_id.as_str(), "Первая"),
                translated(rows[1].block_id.as_str(), "Вторая"),
            ],
        )
        .unwrap();
        assert_eq!(next.copy_text().unwrap(), "Первая\n\nВторая\n\nЧитать ещё");
        assert_eq!(next.source_blocks()[2].bounds, rect(344, 141, 83, 19));

        assert!(next.can_merge_ocr_block(&review_id));
        let mut merged = next
            .retry_after_ocr_edit(
                RequestId::new(),
                next.revision(),
                &review_id,
                OcrBlockEdit::MergeNext,
            )
            .unwrap();
        let original = doc.source_blocks();
        assert_eq!(merged.machine_input_blocks(), original[..1]);
        assert_eq!(merged.source_blocks(), original);
        merged
            .apply_machine_blocks(
                merged.request_id(),
                merged.revision(),
                vec![translated("review", "Объединённый отзыв")],
            )
            .unwrap();
        assert_eq!(
            merged.copy_text().unwrap(),
            "Объединённый отзыв\n\nЧитать ещё"
        );
    }

    #[test]
    fn legacy_multiline_splits_keep_whole_rows_and_reject_disconnected_columns() {
        let rect = |x, y, width| PhysicalRect {
            x,
            y,
            width,
            height: 16,
        };
        let cuts = |fragments: &[PhysicalRect]| {
            let combined = ScreenTextBlock {
                bounds: super::fragment_bounds(fragments).unwrap(),
                fragments: fragments.to_vec(),
                ..block("a", "Several saved rows", 980)
            };
            let frame = Arc::new(
                RgbaFrame::try_new(
                    PhysicalRect {
                        x: 800,
                        y: 200,
                        width: 772,
                        height: 294,
                    },
                    772 * 4,
                    vec![255; 772 * 294 * 4],
                )
                .unwrap(),
            );
            let doc = ScreenTranslationDocument::new(
                RequestId::new(),
                frame,
                vec![combined],
                SourceContext::default(),
                100,
                200,
            )
            .unwrap();
            doc.ocr_split_boundaries(&ScreenBlockId::from("a"))
                .into_iter()
                .map(|b| b.cut_fragment)
                .collect::<Vec<_>>()
        };
        let rows: Vec<_> = (0..8)
            .flat_map(|i| [rect(12, 10 + 18 * i, 40), rect(56, 10 + 18 * i, 30)])
            .collect();
        assert_eq!(cuts(&rows), [2, 4, 6, 8, 10, 12, 14]);
        let spanish = [
            PhysicalRect {
                x: 158,
                y: 109,
                width: 581,
                height: 23,
            },
            PhysicalRect {
                x: 159,
                y: 131,
                width: 567,
                height: 18,
            },
            PhysicalRect {
                x: 160,
                y: 151,
                width: 510,
                height: 18,
            },
        ];
        assert_eq!(cuts(&spanish), [1, 2]);
        let mut columns = rows.clone();
        columns[5].x = 200;
        assert!(cuts(&columns).is_empty());
        let mut reordered = rows;
        reordered[4..8].rotate_left(2);
        assert!(cuts(&reordered).is_empty());
    }

    #[test]
    fn splitting_and_merging_use_the_original_fragments_and_reject_other_columns() {
        use rust_protocol::{PhysicalPoint, PhysicalQuad};

        let rect = |x, y| PhysicalRect {
            x,
            y,
            width: 100,
            height: 18,
        };
        let quad = |r: PhysicalRect| PhysicalQuad {
            points: [
                PhysicalPoint { x: r.x, y: r.y },
                PhysicalPoint {
                    x: r.x + r.width as i32,
                    y: r.y,
                },
                PhysicalPoint {
                    x: r.x + r.width as i32,
                    y: r.y + r.height as i32,
                },
                PhysicalPoint {
                    x: r.x,
                    y: r.y + r.height as i32,
                },
            ],
        };
        let fragments = [rect(10, 10), rect(10, 30)];
        let quads = fragments.map(quad);
        let combined = ScreenTextBlock {
            bounds: super::fragment_bounds(&fragments).unwrap(),
            fragments: fragments.to_vec(),
            fragment_quads: quads.to_vec(),
            ocr_readings_disagree: true,
            ..block("a", "Left next", 990)
        };
        let separate = ScreenTextBlock {
            bounds: rect(280, 30),
            ..block("col", "Other column", 990)
        };
        let mut doc = ScreenTranslationDocument::new(
            RequestId::new(),
            crop(),
            vec![combined, separate],
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap();
        doc.retain_interrupted_translation(None).unwrap();
        let id = ScreenBlockId::from("a");
        assert_eq!(doc.ocr_split_boundaries(&id)[0].cut_fragment, 1);
        assert!(!doc.can_merge_ocr_block(&id));
        assert_eq!(
            super::parse_ocr_split("Left\r\nnext"),
            Some(("Left", "next"))
        );
        assert_eq!(super::parse_ocr_split("Left\n\nnext"), None);
        let mut split = doc
            .retry_after_ocr_edit(
                RequestId::new(),
                doc.revision(),
                &id,
                OcrBlockEdit::Split {
                    first: "Left".into(),
                    second: "Next".into(),
                    cut_fragment: 1,
                },
            )
            .unwrap();
        let input = split.machine_input_blocks();
        assert_eq!(input.len(), 2);
        for (i, block) in input.iter().enumerate() {
            assert_eq!(block.bounds, fragments[i]);
            assert_eq!(block.fragment_quads, [quads[i]]);
            assert!(!block.ocr_readings_disagree);
        }
        assert!(!split.can_merge_ocr_block(&input[1].block_id));
        let mut intervening_region = split.clone();
        let between = intervening_region
            .blocks
            .get_mut(&ScreenBlockId::from("col"))
            .unwrap();
        between.bounds = PhysicalRect {
            x: 20,
            y: 28,
            width: 18,
            height: 2,
        };
        between.fragments = vec![between.bounds];
        assert!(!intervening_region.can_merge_ocr_block(&id));
        split.retain_interrupted_translation(None).unwrap();
        split
            .blocks
            .get_mut(&input[1].block_id)
            .unwrap()
            .ocr_readings_disagree = true;
        let merged = split
            .retry_after_ocr_edit(
                RequestId::new(),
                split.revision(),
                &id,
                OcrBlockEdit::MergeNext,
            )
            .unwrap();
        let input = merged.machine_input_blocks();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].source_text, "Left Next");
        assert_eq!(input[0].fragment_quads, quads);
        assert!(input[0].ocr_readings_disagree);
        assert_eq!(merged.source_blocks().len(), 2);
    }

    #[test]
    fn retaining_every_source_block_has_its_own_display_status() {
        use super::ScreenCopyMode;

        let mut snapshot = document().partial_snapshot(&Default::default()).unwrap();
        assert!(!snapshot.all_source_text_retained());
        for row in &mut snapshot.blocks {
            row.translation.clone_from(&row.source);
            row.completion = BlockCompletion::Completed;
            row.failure_message = None;
        }
        assert!(snapshot.all_source_text_retained());
        assert_eq!(
            snapshot
                .copy_contents(ScreenCopyMode::Translation, None, "Not translated")
                .as_deref(),
            Some("Damage 25\n\nCooldown")
        );
        snapshot.blocks[0].translation = "Урон 25".into();
        assert!(!snapshot.all_source_text_retained());
    }

    #[test]
    fn explicit_copy_choices_handle_ready_and_unfinished_rows() {
        use super::ScreenCopyMode;
        let result = document();
        let mut snapshot = result
            .partial_snapshot(&std::collections::HashMap::from([(
                ScreenBlockId::from("a"),
                "Урон 25".to_owned(),
            )]))
            .unwrap();
        snapshot.blocks[1].translation = "Rejected provider text".into();
        let copy = |mode, selected| snapshot.copy_contents(mode, selected, "[Not translated]");
        assert_eq!(
            copy(ScreenCopyMode::Selected, Some(0)).as_deref(),
            Some("Урон 25")
        );
        assert_eq!(
            copy(ScreenCopyMode::Selected, Some(1)).as_deref(),
            Some("Cooldown")
        );
        assert!(copy(ScreenCopyMode::Selected, None).is_none());
        assert_eq!(
            copy(ScreenCopyMode::Translation, None).as_deref(),
            Some("Урон 25")
        );
        assert_eq!(
            copy(ScreenCopyMode::Original, None).as_deref(),
            Some("Damage 25\n\nCooldown")
        );
        assert_eq!(
            copy(ScreenCopyMode::Both, None).as_deref(),
            Some("Damage 25\nУрон 25\n\nCooldown\n[Not translated]")
        );
    }

    #[test]
    fn persisted_effective_translation_restores_with_its_monotonic_revision() {
        let request_id = RequestId::new();
        let restored = ScreenTranslationDocument::restore(PersistedScreenResult {
            source_uncertain: true,
            route_capabilities: None,
            unavailable_provider: None,
            request_id,
            crop: crop(),
            blocks: vec![block("a", "Cooldown", 900)],
            translations: vec![translated("a", "перезарядка")],
            context: SourceContext::default(),
            revision: 7,
            created_unix_ms: 1_000,
            expires_unix_ms: 2_000,
        })
        .unwrap();

        assert_eq!(restored.revision(), 7);
        assert_eq!(restored.copy_text().unwrap(), "перезарядка");
        let snapshot = restored.result_snapshot().unwrap();
        assert!(snapshot.crop.is_some());
        assert!(snapshot.source_uncertain);
    }

    #[test]
    fn overlapping_emblem_uses_its_own_fragments_as_one_translation_input() {
        let element = |text: &str, x, y, width, height| {
            let bounds = PhysicalRect {
                x,
                y,
                width,
                height,
            };
            ReconstructedElement {
                text: text.into(),
                bounds,
                quad: Some(test_quad(bounds)),
                confidence_milli: 999,
                ocr_readings_disagree: false,
            }
        };
        let other = element("RGB Light", 718, 800, 131, 41);
        let emblem = element("RGB", 137, 821, 72, 38);
        let detail = element("light", 129, 840, 91, 61);
        let blocks = screen_blocks_from_ocr(vec![other.clone(), emblem.clone(), detail.clone()]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].source_text, other.text);
        assert_eq!(blocks[1].source_text, "RGB light");
        assert_eq!(blocks[1].fragments, [emblem.bounds, detail.bounds]);
        assert_eq!(
            blocks[1].fragment_quads,
            [emblem.quad.unwrap(), detail.quad.unwrap()]
        );

        let ambiguous = element("FX", 132, 816, 76, 35);
        let blocks = screen_blocks_from_ocr(vec![emblem, ambiguous, detail]);
        assert!(
            blocks
                .iter()
                .all(|block| !block.source_text.contains(" light"))
        );
    }

    fn test_quad(bounds: PhysicalRect) -> PhysicalQuad {
        use rust_protocol::PhysicalPoint;
        let (x, y) = (bounds.x, bounds.y);
        let (right, bottom) = (x + bounds.width as i32, y + bounds.height as i32);
        PhysicalQuad {
            points: [(x, y), (right, y), (right, bottom), (x, bottom)]
                .map(|(x, y)| PhysicalPoint { x, y }),
        }
    }

    #[test]
    fn ocr_reading_order_gets_stable_request_local_ids() {
        let blocks = screen_blocks_from_ocr(vec![
            rust_ocr_engine::ReconstructedElement {
                quad: None,
                text: "first".to_owned(),
                bounds: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                },
                confidence_milli: 900,
                ocr_readings_disagree: false,
            },
            rust_ocr_engine::ReconstructedElement {
                quad: None,
                text: "second".to_owned(),
                bounds: PhysicalRect {
                    x: 20,
                    y: 30,
                    width: 10,
                    height: 10,
                },
                confidence_milli: 800,
                ocr_readings_disagree: false,
            },
        ]);

        assert_eq!(blocks[0].block_id.as_str(), "screen-block-0000");
        assert_eq!(blocks[1].block_id.as_str(), "screen-block-0001");
        assert_eq!(blocks[1].source_text, "second");
        assert_eq!(blocks[1].bounds.x, 20);
        assert_eq!(blocks[1].bounds.y, 30);
    }

    #[test]
    fn merged_visual_row_keeps_stable_id_fragments_and_late_edit_target() {
        let damage_type = rust_ocr_engine::ReconstructedElement {
            quad: None,
            text: "DAMAGE TYPE:I".to_owned(),
            bounds: PhysicalRect {
                x: 30,
                y: 180,
                width: 112,
                height: 21,
            },
            confidence_milli: 990,
            ocr_readings_disagree: false,
        };
        let magical = rust_ocr_engine::ReconstructedElement {
            quad: None,
            text: "Magical".to_owned(),
            bounds: PhysicalRect {
                x: 135,
                y: 185,
                width: 51,
                height: 14,
            },
            confidence_milli: 980,
            ocr_readings_disagree: false,
        };
        let blocks = screen_blocks_from_ocr(vec![damage_type.clone(), magical.clone()]);

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id.as_str(), "screen-block-0000");
        assert_eq!(blocks[0].source_text, "DAMAGE TYPE:I Magical");
        assert_eq!(
            blocks[0].fragments,
            vec![damage_type.bounds, magical.bounds]
        );

        let request_id = RequestId::new();
        let block_id = blocks[0].block_id.clone();
        let mut document = ScreenTranslationDocument::new(
            request_id,
            crop(),
            blocks,
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap();
        document
            .save_user_edit(
                &block_id,
                0,
                UserTranslationEdit::new("ТИП УРОНА: Магический"),
            )
            .unwrap();
        document
            .apply_machine_blocks(
                request_id,
                0,
                vec![translated(block_id.as_str(), "Машинный перевод")],
            )
            .unwrap();

        assert_eq!(
            document.effective_translation(&block_id),
            Some("ТИП УРОНА: Магический")
        );
        assert_eq!(document.source_blocks()[0].fragments.len(), 2);
    }

    #[test]
    fn merged_visual_row_counts_each_numeric_fragment_once() {
        let blocks = screen_blocks_from_ocr(vec![
            rust_ocr_engine::ReconstructedElement {
                quad: None,
                text: "DAMAGE".to_owned(),
                bounds: PhysicalRect {
                    x: 30,
                    y: 180,
                    width: 70,
                    height: 20,
                },
                confidence_milli: 990,
                ocr_readings_disagree: false,
            },
            rust_ocr_engine::ReconstructedElement {
                quad: None,
                text: "25".to_owned(),
                bounds: PhysicalRect {
                    x: 105,
                    y: 182,
                    width: 20,
                    height: 16,
                },
                confidence_milli: 990,
                ocr_readings_disagree: false,
            },
        ]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].source_text, "DAMAGE 25");
        assert!(
            preservation_warnings(&blocks[0].source_text, "УРОН 25")
                .into_iter()
                .all(|warning| warning.kind != PreservationKind::Number)
        );
    }

    #[test]
    fn machine_mapping_must_be_unique_complete_and_known() {
        let mut document = document();
        let request_id = document.request_id();

        assert_eq!(
            document.apply_machine_blocks(request_id, 0, vec![translated("a", "Урон 25")]),
            Err(DocumentError::MissingBlockId)
        );
        assert_eq!(
            document.apply_machine_blocks(
                request_id,
                0,
                vec![translated("a", "Урон 25"), translated("a", "Повтор")]
            ),
            Err(DocumentError::DuplicateBlockId)
        );
        assert_eq!(
            document.apply_machine_blocks(
                request_id,
                0,
                vec![translated("a", "Урон 25"), translated("unknown", "?")]
            ),
            Err(DocumentError::UnknownBlockId)
        );
    }

    #[test]
    fn stale_request_and_revision_are_rejected() {
        let mut document = document();
        assert_eq!(
            document.apply_machine_blocks(
                RequestId::new(),
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")]
            ),
            Err(DocumentError::RequestMismatch)
        );
        assert_eq!(
            document.save_user_edit(
                &ScreenBlockId::from("a"),
                7,
                UserTranslationEdit::new("Урон 25")
            ),
            Err(DocumentError::RevisionMismatch)
        );
        assert_eq!(
            document.apply_machine_blocks(
                document.request_id(),
                7,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")]
            ),
            Err(DocumentError::RevisionMismatch)
        );
    }

    #[test]
    fn user_edit_wins_when_the_matching_machine_result_arrives_late() {
        let mut document = document();
        let request_id = document.request_id();
        document
            .save_user_edit(
                &ScreenBlockId::from("a"),
                0,
                UserTranslationEdit::new("Исправленный урон 25"),
            )
            .unwrap();

        document
            .apply_machine_blocks(
                request_id,
                0,
                vec![
                    translated("a", "Машинный урон 25"),
                    translated("b", "Перезарядка"),
                ],
            )
            .unwrap();

        assert_eq!(
            document.effective_translation(&ScreenBlockId::from("a")),
            Some("Исправленный урон 25")
        );
        assert_eq!(document.revision(), 2);
    }

    #[test]
    fn preservation_warnings_and_low_confidence_remain_block_scoped() {
        let request_id = RequestId::new();
        let mut document = ScreenTranslationDocument::new(
            request_id,
            crop(),
            vec![block(
                "a",
                "Open https://example.com for {count} items: 25 ™",
                620,
            )],
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap();
        document
            .apply_machine_blocks(request_id, 0, vec![translated("a", "Открыть список")])
            .unwrap();

        let state = document.block(&ScreenBlockId::from("a")).unwrap();
        assert!(state.low_confidence());
        for kind in [
            PreservationKind::Number,
            PreservationKind::Url,
            PreservationKind::Placeholder,
            PreservationKind::ProtectedSymbol,
        ] {
            assert!(state.warnings().iter().any(|warning| warning.kind == kind));
        }
    }

    #[test]
    fn preservation_warnings_compare_exact_counted_numbers_instead_of_substrings() {
        let warnings = preservation_warnings("25 25 -7", "125 25 +7");

        assert!(
            warnings.iter().any(|warning| {
                warning.kind == PreservationKind::Number && warning.token == "25"
            })
        );
        assert!(
            warnings.iter().any(|warning| {
                warning.kind == PreservationKind::Number && warning.token == "-7"
            })
        );
    }

    #[test]
    fn named_month_date_has_no_false_warning_after_translation_or_edit() {
        let request_id = RequestId::new();
        let block_id = ScreenBlockId::from("date");
        let mut document = ScreenTranslationDocument::new(
            request_id,
            crop(),
            vec![block(
                "date",
                "February 10,2026. Collect within 30 days.",
                980,
            )],
            SourceContext::default(),
            1_000,
            2_000,
        )
        .unwrap();
        document
            .apply_machine_blocks(
                request_id,
                0,
                vec![translated(
                    "date",
                    "10 февраля 2026 года. Получить в течение 30 дней.",
                )],
            )
            .unwrap();
        assert!(document.block(&block_id).unwrap().warnings().is_empty());
        document
            .save_user_edit(
                &block_id,
                document.revision(),
                UserTranslationEdit::new("Получить в течение 30 дней. Дата: 10 февраля 2026 года."),
            )
            .unwrap();
        assert!(document.block(&block_id).unwrap().warnings().is_empty());
        document
            .save_user_edit(
                &block_id,
                document.revision(),
                UserTranslationEdit::new("Получить в течение 30 дней. Дата: 11 февраля 2026 года."),
            )
            .unwrap();
        assert!(
            document
                .block(&block_id)
                .unwrap()
                .warnings()
                .iter()
                .any(|warning| {
                    warning.kind == PreservationKind::Number && warning.token == "10"
                })
        );
    }

    #[test]
    fn named_month_date_warning_exception_keeps_generic_numbers_exact() {
        for source in [
            "Cost 10,2026",
            "February 10,2026%",
            "February 1,234",
            "February 10,2026s",
            "February 10,2026/1",
            "February -10,2026",
        ] {
            let changed = source.replace(',', ", ");
            assert!(
                preservation_warnings(source, &changed)
                    .iter()
                    .any(|warning| { warning.kind == PreservationKind::Number }),
                "numeric spelling unexpectedly relaxed: {source}"
            );
        }
        assert!(
            preservation_warnings("February 10,2026; 30 30", "10 февраля 2026; 30")
                .iter()
                .any(|warning| warning.kind == PreservationKind::Number)
        );
    }

    #[test]
    fn copy_projection_uses_edits_and_pixel_expiry_keeps_text() {
        let mut document = document();
        let request_id = document.request_id();
        document
            .apply_machine_blocks(
                request_id,
                0,
                vec![translated("a", "Урон 25"), translated("b", "Перезарядка")],
            )
            .unwrap();
        let revision = document.revision();
        document
            .save_user_edit(
                &ScreenBlockId::from("b"),
                revision,
                UserTranslationEdit::new("Время восстановления"),
            )
            .unwrap();

        assert_eq!(
            document.copy_text().unwrap(),
            "Урон 25\n\nВремя восстановления"
        );
        assert!(document.expire_pixels(1_999).is_none());
        assert!(document.expire_pixels(2_000).is_some());
        assert!(!document.has_pixels());
        assert_eq!(document.source_text(), "Damage 25\n\nCooldown");
        assert_eq!(
            document.copy_text().unwrap(),
            "Урон 25\n\nВремя восстановления"
        );
    }
}
