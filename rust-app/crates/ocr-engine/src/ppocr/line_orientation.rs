use std::{collections::HashMap, sync::Arc};

use image::RgbImage;
use oar_ocr_core::{
    core::traits::{adapter::ModelAdapter, task::ImageTaskInput},
    domain::{
        adapters::TextLineOrientationAdapter,
        tasks::text_line_orientation::TextLineOrientationConfig,
    },
};

use super::{CancellationToken, CroppedLine, OcrError};

const BATCH_SIZE: usize = 64;
const MIN_CONFIDENCE: f32 = 0.75;
const CONFLICT_TURNED_SCORE: f32 = 0.97;
const CONFLICT_SCORE_GAIN: f32 = 0.10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RotationEvidence {
    Confirmed,
    ConflictingUpright,
}

pub(super) struct RotationCandidate {
    pub(super) image: Arc<RgbImage>,
    pub(super) evidence: RotationEvidence,
}

#[derive(Clone, Copy)]
struct Orientation {
    class_id: usize,
    score: f32,
}

impl Orientation {
    fn check_conflict(self) -> bool {
        self.class_id == 0 && self.score <= 1.0 - CONFLICT_SCORE_GAIN
    }

    fn after_turn(self, turned: Self) -> Option<RotationEvidence> {
        if turned.class_id != 0 {
            return None;
        }
        if self.class_id == 1 {
            return Some(RotationEvidence::Confirmed);
        }
        (self.check_conflict()
            && turned.score >= CONFLICT_TURNED_SCORE
            && turned.score - self.score >= CONFLICT_SCORE_GAIN)
            .then_some(RotationEvidence::ConflictingUpright)
    }
}

pub(super) fn config() -> TextLineOrientationConfig {
    TextLineOrientationConfig {
        score_threshold: MIN_CONFIDENCE,
        topk: 1,
    }
}

fn classify(
    model: &TextLineOrientationAdapter,
    images: Vec<Arc<RgbImage>>,
    cancellation: &CancellationToken,
) -> Result<Option<Vec<Option<Orientation>>>, OcrError> {
    if cancellation.is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    let count = images.len();
    let result = model.execute(ImageTaskInput::from_arc_images(images), None);
    if cancellation.is_cancelled() {
        return Err(OcrError::Cancelled);
    }
    Ok(result.ok().and_then(|output| {
        (output.classifications.len() == count).then(|| {
            output
                .classifications
                .into_iter()
                .map(|choices| {
                    choices.first().and_then(|item| {
                        (item.class_id <= 1 && (MIN_CONFIDENCE..=1.0).contains(&item.score))
                            .then_some(Orientation {
                                class_id: item.class_id,
                                score: item.score,
                            })
                    })
                })
                .collect()
        })
    }))
}

/// Check both directions. A conflicting pair of upright votes can request a
/// reread, but cannot by itself authorize a rotation.
pub(super) fn rotation_candidates(
    model: &TextLineOrientationAdapter,
    crops: &[CroppedLine],
    check_conflict: impl Fn(usize) -> bool,
    cancellation: &CancellationToken,
) -> Result<HashMap<usize, RotationCandidate>, OcrError> {
    let mut candidates = HashMap::new();
    for (batch, chunk) in crops.chunks(BATCH_SIZE).enumerate() {
        let images = chunk.iter().map(|crop| Arc::clone(&crop.image)).collect();
        let Some(initial) = classify(model, images, cancellation)? else {
            continue;
        };
        let (indices, turned): (Vec<_>, Vec<_>) = chunk
            .iter()
            .zip(initial)
            .enumerate()
            .filter_map(|(index, (crop, initial))| {
                let initial = initial?;
                let index = batch * BATCH_SIZE + index;
                (initial.class_id == 1 || (initial.check_conflict() && check_conflict(index))).then(
                    || {
                        (
                            (index, initial),
                            Arc::new(image::imageops::rotate180(&*crop.image)),
                        )
                    },
                )
            })
            .unzip();
        if turned.is_empty() {
            continue;
        }
        if let Some(result) = classify(model, turned.clone(), cancellation)? {
            for (((index, initial), image), turned) in indices.into_iter().zip(turned).zip(result) {
                if let Some(evidence) = turned.and_then(|turned| initial.after_turn(turned)) {
                    candidates.insert(index, RotationCandidate { image, evidence });
                }
            }
        }
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::{Orientation, RotationEvidence};

    #[test]
    fn conflicting_upright_votes_can_trigger_a_reread_without_confirming_rotation() {
        let orientation = |class_id, score| Orientation { class_id, score };
        let turned = orientation(0, 0.990_256);
        assert_eq!(
            orientation(0, 0.862_612).after_turn(turned),
            Some(RotationEvidence::ConflictingUpright)
        );
        assert_eq!(
            orientation(1, 0.871_545).after_turn(orientation(0, 0.977_894)),
            Some(RotationEvidence::Confirmed)
        );
        assert_eq!(
            orientation(0, 0.989_253).after_turn(orientation(0, 0.777_359)),
            None
        );
        assert_eq!(orientation(0, 0.85).after_turn(orientation(0, 0.96)), None);
        assert_eq!(orientation(0, 0.898).after_turn(turned), None);
        assert_eq!(orientation(1, 0.88).after_turn(orientation(1, 0.99)), None);
    }
}
