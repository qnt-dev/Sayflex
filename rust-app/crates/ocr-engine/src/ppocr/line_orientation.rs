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
) -> Result<Option<Vec<Option<usize>>>, OcrError> {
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
                            .then_some(item.class_id)
                    })
                })
                .collect()
        })
    }))
}

/// Check the same pixels in both directions before overriding a confident reading.
pub(super) fn confirmed_rotations(
    model: &TextLineOrientationAdapter,
    crops: &[CroppedLine],
    cancellation: &CancellationToken,
) -> Result<HashMap<usize, Arc<RgbImage>>, OcrError> {
    let mut confirmed = HashMap::new();
    for (batch, chunk) in crops.chunks(BATCH_SIZE).enumerate() {
        let images = chunk.iter().map(|crop| Arc::clone(&crop.image)).collect();
        let Some(initial) = classify(model, images, cancellation)? else {
            continue;
        };
        let (indices, turned): (Vec<_>, Vec<_>) = chunk
            .iter()
            .zip(initial)
            .enumerate()
            .filter(|(_, (_, direction))| *direction == Some(1))
            .map(|(index, (crop, _))| {
                (
                    batch * BATCH_SIZE + index,
                    Arc::new(image::imageops::rotate180(&*crop.image)),
                )
            })
            .unzip();
        if turned.is_empty() {
            continue;
        }
        if let Some(result) = classify(model, turned.clone(), cancellation)? {
            for ((index, image), direction) in indices.into_iter().zip(turned).zip(result) {
                if direction == Some(0) {
                    confirmed.insert(index, image);
                }
            }
        }
    }
    Ok(confirmed)
}
