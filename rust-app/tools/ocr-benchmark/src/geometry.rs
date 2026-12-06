use anyhow::{Result, ensure};
use rust_protocol::PhysicalRect;
use serde_json::{Value, json};

pub(super) type NormalizedBounds = [f64; 4];

const MIN_ROW_IOU: f64 = 0.30;

/// Compares raw OCR or reconstructed source rows to annotated image bounds.
pub(super) fn measure_row_geometry(
    reference: Option<&[NormalizedBounds]>,
    rows: impl IntoIterator<Item = PhysicalRect>,
    image_size: (u32, u32),
) -> Result<Value> {
    let Some(reference) = reference else {
        return Ok(json!({ "status": "not_annotated" }));
    };
    ensure!(image_size.0 > 0 && image_size.1 > 0, "empty fixture image");
    for &[left, top, right, bottom] in reference {
        ensure!(
            [left, top, right, bottom]
                .iter()
                .all(|coordinate| (0.0..=1.0).contains(coordinate))
                && left < right
                && top < bottom,
            "invalid normalized fixture row bounds"
        );
    }

    let observed: Vec<_> = rows
        .into_iter()
        .map(|bounds| normalized_bounds(bounds, image_size))
        .collect();
    let mut candidates = Vec::new();
    for (reference_index, &expected) in reference.iter().enumerate() {
        for (observed_index, &actual) in observed.iter().enumerate() {
            if let Some(actual) = actual {
                let score = overlap_iou(expected, actual);
                if score >= MIN_ROW_IOU {
                    candidates.push((score, reference_index, observed_index));
                }
            }
        }
    }

    // A broad or duplicate prediction can account for at most one reference row.
    candidates.sort_by(|first, second| second.0.total_cmp(&first.0));
    let mut matched_reference = vec![None; reference.len()];
    let mut matched_observed = vec![false; observed.len()];
    let mut matched = 0;
    let mut overlap_sum = 0.0;
    for (score, reference_index, observed_index) in candidates {
        if matched_reference[reference_index].is_none() && !matched_observed[observed_index] {
            matched_reference[reference_index] = Some(observed_index);
            matched_observed[observed_index] = true;
            matched += 1;
            overlap_sum += score;
        }
    }
    let ordered_indices: Vec<_> = matched_reference.into_iter().flatten().collect();
    let order_preserved =
        (matched >= 2).then(|| ordered_indices.windows(2).all(|pair| pair[0] < pair[1]));

    Ok(json!({
        "status": "measured",
        "match_iou_threshold": MIN_ROW_IOU,
        "reference_rows": reference.len(),
        "observed_rows": observed.len(),
        "matched_rows": matched,
        "unmatched_reference_rows": reference.len() - matched,
        "unmatched_observed_rows": observed.len() - matched,
        "out_of_crop_or_empty_rows": observed.iter().filter(|row| row.is_none()).count(),
        "row_recall": (!reference.is_empty()).then(|| matched as f64 / reference.len() as f64),
        "row_precision": (!observed.is_empty()).then(|| matched as f64 / observed.len() as f64),
        "mean_matched_iou": (matched > 0).then(|| overlap_sum / matched as f64),
        "reference_order_preserved": order_preserved
    }))
}

fn normalized_bounds(bounds: PhysicalRect, image_size: (u32, u32)) -> Option<NormalizedBounds> {
    let left = i64::from(bounds.x);
    let top = i64::from(bounds.y);
    let right = left + i64::from(bounds.width);
    let bottom = top + i64::from(bounds.height);
    let (width, height) = image_size;
    if left < 0
        || top < 0
        || right > i64::from(width)
        || bottom > i64::from(height)
        || left == right
        || top == bottom
    {
        return None;
    }
    Some([
        left as f64 / f64::from(width),
        top as f64 / f64::from(height),
        right as f64 / f64::from(width),
        bottom as f64 / f64::from(height),
    ])
}

fn overlap_iou(first: NormalizedBounds, second: NormalizedBounds) -> f64 {
    let [al, at, ar, ab] = first;
    let [bl, bt, br, bb] = second;
    let intersection = (ar.min(br) - al.max(bl)).max(0.0) * (ab.min(bb) - at.max(bt)).max(0.0);
    let union = (ar - al) * (ab - at) + (br - bl) * (bb - bt) - intersection;
    intersection / union
}

#[cfg(test)]
mod tests {
    use rust_protocol::PhysicalRect;

    use super::{NormalizedBounds, measure_row_geometry};

    fn observed(x: i32, y: i32, width: u32, height: u32) -> PhysicalRect {
        PhysicalRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn geometry_measures_order_and_counts_duplicate_and_missing_rows() {
        let expected: [NormalizedBounds; 3] = [
            [0.1, 0.1, 0.4, 0.2],
            [0.1, 0.3, 0.4, 0.4],
            [0.1, 0.7, 0.4, 0.8],
        ];
        let report = measure_row_geometry(
            Some(&expected),
            [
                observed(10, 30, 30, 10),
                observed(10, 10, 30, 10),
                observed(10, 10, 30, 10),
                observed(-1, 75, 5, 5),
            ],
            (100, 100),
        )
        .unwrap();

        assert_eq!(report["matched_rows"], 2);
        assert_eq!(report["unmatched_reference_rows"], 1);
        assert_eq!(report["unmatched_observed_rows"], 2);
        assert_eq!(report["out_of_crop_or_empty_rows"], 1);
        assert_eq!(report["mean_matched_iou"], 1.0);
        assert_eq!(report["reference_order_preserved"], false);
    }

    #[test]
    fn absent_geometry_annotations_cannot_pass_as_measured() {
        let report = measure_row_geometry(None, [observed(1, 1, 5, 5)], (10, 10)).unwrap();
        assert_eq!(report["status"], "not_annotated");
        assert!(report.get("row_recall").is_none());
    }
}
