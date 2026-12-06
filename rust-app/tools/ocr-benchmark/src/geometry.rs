use std::collections::VecDeque;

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

    // Start with the strongest overlaps and repair matches that would otherwise
    // leave a matchable row unmatched. Each box can still match only once.
    candidates.sort_by(|first, second| second.0.total_cmp(&first.0));
    let mut alternatives = vec![Vec::new(); reference.len()];
    let mut matched_reference = vec![None; reference.len()];
    let mut matched_observed = vec![None; observed.len()];
    for (score, reference_index, observed_index) in candidates {
        alternatives[reference_index].push((observed_index, score));
        if matched_reference[reference_index].is_none()
            && matched_observed[observed_index].is_none()
        {
            matched_reference[reference_index] = Some(observed_index);
            matched_observed[observed_index] = Some((reference_index, score));
        }
    }
    for reference_index in 0..reference.len() {
        if matched_reference[reference_index].is_none() {
            find_augmenting_match(
                reference_index,
                &alternatives,
                &mut matched_reference,
                &mut matched_observed,
            );
        }
    }
    let ordered_indices: Vec<_> = matched_reference.into_iter().flatten().collect();
    let matched = ordered_indices.len();
    let overlap_sum: f64 = matched_observed
        .iter()
        .flatten()
        .map(|(_, score)| score)
        .sum();
    let order_preserved =
        (matched >= 2).then(|| ordered_indices.windows(2).all(|pair| pair[0] < pair[1]));

    Ok(json!({
        "status": "measured",
        "matching": "maximum_cardinality",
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

fn find_augmenting_match(
    unmatched: usize,
    alternatives: &[Vec<(usize, f64)>],
    matched_reference: &mut [Option<usize>],
    matched_observed: &mut [Option<(usize, f64)>],
) {
    let mut pending = VecDeque::from([unmatched]);
    let mut reached_from = vec![None; matched_observed.len()];
    while let Some(reference) = pending.pop_front() {
        for &(observed, score) in &alternatives[reference] {
            if reached_from[observed].is_some() {
                continue;
            }
            reached_from[observed] = Some((reference, score));
            if let Some((owner, _)) = matched_observed[observed] {
                pending.push_back(owner);
                continue;
            }
            // Reassign along the path back to the original unmatched row.
            let mut vacant = observed;
            while let Some((row, overlap)) = reached_from[vacant] {
                matched_observed[vacant] = Some((row, overlap));
                let Some(previous) = matched_reference[row].replace(vacant) else {
                    break;
                };
                vacant = previous;
            }
            return;
        }
    }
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

    #[test]
    fn a_wide_box_does_not_hide_a_second_matchable_row() {
        let expected = [[0.1, 0.1, 0.5, 0.2], [0.1, 0.2, 0.5, 0.3]];
        // The tall box overlaps the first row more than its narrow box does,
        // but the tall box is also the only one that can match the second row.
        let report = measure_row_geometry(
            Some(&expected),
            [observed(10, 10, 40, 5), observed(10, 10, 40, 17)],
            (100, 100),
        )
        .unwrap();
        assert_eq!(report["matched_rows"], 2);
        assert_eq!(report["row_recall"], 1.0);
        assert_eq!(report["reference_order_preserved"], true);
    }
}
