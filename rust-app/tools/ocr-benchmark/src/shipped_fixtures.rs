use std::{io::Write, path::Path};

use anyhow::{Context, Result, ensure};
use image::RgbaImage;
use rust_ocr_engine::{reconstruct_text, reconstruct_visual_paragraphs, reconstruct_visual_rows};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalQuad, PhysicalRect};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(test)]
use super::application_text;
use super::geometry::measure_row_geometry;
use super::metrics::{character_edits, normalized_cer, word_counts};
use super::{
    Args, Fixture, WorkerSession, application_visual_rows, paragraph_text, sha256_file,
    worker_lines,
};

#[derive(Deserialize)]
struct GroundTruth {
    file: String,
    sha256: String,
    #[serde(default)]
    exact_text: bool,
    #[serde(default)]
    auto: bool,
    #[serde(default)]
    ink_threshold: Option<u8>,
    /// Recovery fixtures may annotate the exact existing box for a row
    /// whose original detector padding is larger than the general IoU target.
    #[serde(default)]
    retained_bounds: Vec<Option<PhysicalRect>>,
    /// Glyph extents in application reading order, with exclusive right/bottom edges.
    ink: Vec<[u32; 4]>,
    /// Reading orientation of every line in a horizontal text fixture.
    #[serde(default)]
    horizontal_orientation: Option<HorizontalOrientation>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HorizontalOrientation {
    Upright,
    UpsideDown,
}

fn open_shipped_worker(args: &Args) -> Result<WorkerSession> {
    let worker = args
        .ocr_worker
        .as_deref()
        .context("--ocr-worker is required")?
        .canonicalize()?;
    let bundle = args
        .ocr_bundle
        .as_deref()
        .context("--ocr-bundle is required")?
        .canonicalize()?;
    let catalog = rust_model_manager::screen_ocr_bundle();
    ensure!(
        bundle.file_name().and_then(|name| name.to_str()) == Some(catalog.id.as_str()),
        "expected the supplied bundle directory to be named {}",
        catalog.id
    );
    for artifact in &catalog.artifacts {
        let path = bundle.join(&artifact.relative_path);
        ensure!(
            sha256_file(&path).with_context(|| format!("read {}", path.display()))?
                == artifact.installed_sha256(),
            "shipped OCR model hash mismatch: {}",
            path.display()
        );
    }
    // WorkerSession checks the receipt and the actual engine/protocol handshake.
    // Never enter model installation, network fetches, or the comparator engines.
    WorkerSession::spawn(&worker, &bundle)
}

pub(super) fn measure(
    args: &Args,
    fixtures: &[Fixture],
    root: &Path,
    output: &mut impl Write,
) -> Result<()> {
    ensure!(!fixtures.is_empty(), "empty OCR quality manifest");
    let worker_path = args
        .ocr_worker
        .as_deref()
        .context("--ocr-worker is required")?;
    let worker_sha256 = sha256_file(worker_path)?;
    let mut session = open_shipped_worker(args)?;
    for fixture in fixtures {
        let path = root.join(&fixture.file);
        // Validate the same bytes we decode, so a receipt cannot identify a
        // different revision of the fixture than the one the worker saw.
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        if let Some(expected) = &fixture.sha256 {
            ensure!(
                expected.eq_ignore_ascii_case(&sha256),
                "OCR quality fixture hash mismatch: {}",
                path.display()
            );
        }
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes.as_slice()));
        if let Some(format) = path
            .extension()
            .and_then(image::ImageFormat::from_extension)
        {
            reader.set_format(format);
        }
        let image = reader
            .decode()
            .with_context(|| format!("decode {}", path.display()))?
            .to_rgba8();
        drop(bytes);
        let policy = if fixture.language == "auto" {
            OcrLanguagePolicy::Auto
        } else {
            OcrLanguagePolicy::Prefer(vec![fixture.language.clone()])
        };
        let (id, event, time) = session.read_image(&image, policy)?;
        let (lines, elapsed_ms) = worker_lines(id, event, time)
            .with_context(|| format!("recognize {}", path.display()))?;
        let visual_rows = application_visual_rows(&lines);
        let paragraphs = reconstruct_visual_paragraphs(&visual_rows);
        let actual = paragraph_text(&paragraphs);
        let reconstructed_cer = normalized_cer(&fixture.expected, &actual);
        let image_size = (image.width(), image.height());
        let raw_geometry = measure_row_geometry(
            fixture.reference_visual_rows.as_deref(),
            lines.iter().map(|line| line.bounds),
            image_size,
        )
        .with_context(|| format!("score raw OCR geometry for {}", path.display()))?;
        let geometry = measure_row_geometry(
            fixture.reference_visual_rows.as_deref(),
            visual_rows.iter().map(|row| row.bounds),
            image_size,
        )
        .with_context(|| format!("score source geometry for {}", path.display()))?;
        let (reference_words, recognized_words, matched_words) =
            word_counts(&fixture.expected, &actual);
        let recall = (reference_words != 0).then(|| matched_words as f64 / reference_words as f64);
        let precision =
            (recognized_words != 0).then(|| matched_words as f64 / recognized_words as f64);
        let record = json!({
            "fixture": fixture.file, "sha256": sha256, "worker_sha256": worker_sha256,
            "language": fixture.language, "width": image.width(), "height": image.height(),
            "normalized_char_distance": reconstructed_cer,
            "reference_words": reference_words, "recognized_words": recognized_words,
            "matched_words": matched_words, "word_recall": recall, "word_precision": precision,
            "raw_worker_accuracy": raw_worker_accuracy(&fixture.expected, &lines),
            "raw_worker_geometry": raw_geometry,
            "reconstructed_text_accuracy": {
                "normalized_char_distance": reconstructed_cer,
                "word_recall": recall, "word_precision": precision,
                "visual_rows": visual_rows.len(), "paragraphs": paragraphs.len()
            },
            "reconstructed_geometry": geometry,
            "rendered_delivery": { "status": "not_measured" },
            "elapsed_ms": elapsed_ms
        });
        serde_json::to_writer(&mut *output, &record)?;
        writeln!(output)?;
    }
    output.flush()?;
    Ok(())
}

fn raw_worker_accuracy(expected: &str, lines: &[OcrLine]) -> Value {
    let actual = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let raw = character_edits(expected, &actual);
    let fold_whitespace = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let folded = character_edits(&fold_whitespace(expected), &fold_whitespace(&actual));
    let (reference_tokens, recognized_tokens, matched_tokens) = word_counts(expected, &actual);
    let recall = (reference_tokens != 0).then(|| matched_tokens as f64 / reference_tokens as f64);
    let precision =
        (recognized_tokens != 0).then(|| matched_tokens as f64 / recognized_tokens as f64);
    json!({
        "raw_character_edits": raw.edits,
        "reference_characters": raw.reference_characters,
        "raw_character_error_rate": raw.error_rate(),
        "whitespace_folded_character_edits": folded.edits,
        "whitespace_folded_reference_characters": folded.reference_characters,
        "whitespace_folded_raw_character_error_rate": folded.error_rate(),
        "reference_tokens": reference_tokens,
        "recognized_tokens": recognized_tokens,
        "matched_tokens": matched_tokens,
        "token_recall": recall,
        "token_precision": precision,
    })
}

pub(super) fn run(
    args: &Args,
    fixtures: &[Fixture],
    root: &Path,
    output: &mut impl Write,
) -> Result<()> {
    let mut session = open_shipped_worker(args)?;
    let cases: Vec<GroundTruth> = serde_json::from_str(include_str!(
        "../../../tests/fixtures/ocr-screen/ink-regions.json"
    ))?;
    ensure!(!cases.is_empty(), "empty OCR fixture gate");
    let mut failed = Vec::new();
    for case in cases {
        let (policy, policy_name) = if case.auto {
            (OcrLanguagePolicy::Auto, "auto")
        } else {
            (
                OcrLanguagePolicy::Prefer(vec!["en".into(), "ru".into()]),
                "prefer-en-ru",
            )
        };
        let result = (|| -> Result<Value> {
            let expected = fixtures
                .iter()
                .find(|fixture| fixture.file == case.file)
                .with_context(|| format!("missing fixture {} in manifest", case.file))?;
            let path = root.join(&case.file);
            ensure!(sha256_file(&path)? == case.sha256, "fixture hash mismatch");
            let image = image::open(path)?.to_rgba8();
            let (id, event, time) = session.read_image(&image, policy)?;
            let (lines, elapsed) = worker_lines(id, event, time)?;
            let rows = check(
                &image,
                &lines,
                &expected.expected,
                &case.ink,
                case.exact_text,
                case.ink_threshold.unwrap_or(60),
                &case.retained_bounds,
            )?;
            if let Some(orientation) = case.horizontal_orientation {
                check_horizontal_orientation(&lines, orientation)?;
            }
            Ok(
                json!({"fixture":case.file, "policy":policy_name, "sha256":case.sha256, "passed":true,
                "elapsed_ms":elapsed, "rows":rows}),
            )
        })();
        let record = result.unwrap_or_else(|error| {
            let diagnostic = format!("{error:#}");
            failed.push(format!("{} ({policy_name}): {diagnostic}", case.file));
            json!({"fixture":case.file, "policy":policy_name, "passed":false, "error":diagnostic})
        });
        serde_json::to_writer(&mut *output, &record)?;
        writeln!(output)?;
    }
    output.flush()?;
    ensure!(
        failed.is_empty(),
        "OCR fixture gate failed:\n{}",
        failed.join("\n")
    );
    Ok(())
}

fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect()
}

fn matches_text(actual: &str, expected: &str, exact: bool) -> bool {
    if exact {
        actual.split_whitespace().eq(expected.split_whitespace())
    } else {
        words(actual) == words(expected)
    }
}

fn check(
    image: &RgbaImage,
    lines: &[OcrLine],
    expected: &str,
    ink: &[[u32; 4]],
    exact_text: bool,
    ink_threshold: u8,
    retained_bounds: &[Option<PhysicalRect>],
) -> Result<Vec<Value>> {
    let expected_rows: Vec<_> = expected
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    ensure!(
        ink.len() == expected_rows.len(),
        "fixture text and geometry row counts differ"
    );
    ensure!(
        retained_bounds.is_empty() || retained_bounds.len() == ink.len(),
        "fixture has the wrong number of retained boxes"
    );
    if expected_rows.is_empty() {
        ensure!(
            lines.is_empty(),
            "blank image produced {} detections",
            lines.len()
        );
        return Ok(Vec::new());
    }
    let page = PhysicalRect {
        x: 0,
        y: 0,
        width: image.width(),
        height: image.height(),
    };
    for line in lines {
        ensure!(
            line.quad
                .is_some_and(|q| q.is_within(line.bounds) && q.is_within(page)),
            "missing or invalid OCR polygon for {:?}",
            line.text
        );
    }
    let text =
        reconstruct_text(lines, 350).map_err(|kind| anyhow::anyhow!("reconstruction: {kind:?}"))?;
    let rows = reconstruct_visual_rows(&text.elements);
    ensure!(
        rows.len() == expected_rows.len(),
        "expected {} visual rows, got {}",
        expected_rows.len(),
        rows.len()
    );
    let mut report = Vec::new();
    for (index, ((row, expected_row), &region)) in
        rows.iter().zip(expected_rows).zip(ink).enumerate()
    {
        ensure!(
            matches_text(&row.text, expected_row, exact_text),
            "expected {expected_row:?}, got {:?}",
            row.text
        );
        let (coverage, iou) = region_scores(
            image,
            region,
            row.bounds,
            &row.fragment_quads,
            ink_threshold,
        )?;
        let kept_original_box = retained_bounds.get(index).copied().flatten() == Some(row.bounds);
        // Every mask must cover the ink, including exact inherited detector boxes.
        ensure!(
            coverage >= 0.90 && (iou >= 0.40 || kept_original_box),
            "{expected_row:?}: ink coverage {coverage:.3}, box IoU {iou:.3}"
        );
        report.push(
            json!({"text":row.text, "bounds":row.bounds, "fragment_quads":row.fragment_quads,
            "ink_coverage":coverage, "box_iou":iou}),
        );
    }
    let blocks = reconstruct_visual_paragraphs(&rows);
    let actual = blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        matches_text(&actual, expected, exact_text),
        "application blocks changed reading order: {actual:?}"
    );
    // A separate source paragraph (a column in the two-column fixture) may
    // have several blocks. No block may cross the annotated paragraph break.
    let mut block_ends = Vec::new();
    let mut end = 0;
    for block in &blocks {
        end += words(&block.text).len();
        block_ends.push(end);
    }
    let mut expected_end = 0;
    for paragraph in expected.split("\n\n") {
        expected_end += words(paragraph).len();
        ensure!(
            block_ends.contains(&expected_end),
            "application block crossed a paragraph boundary"
        );
    }
    Ok(report)
}

fn check_horizontal_orientation(lines: &[OcrLine], expected: HorizontalOrientation) -> Result<()> {
    ensure!(!lines.is_empty(), "horizontal fixture produced no lines");
    for line in lines {
        let quad = line
            .quad
            .context("missing OCR polygon for orientation fixture")?;
        let [start, end, ..] = quad.points;
        let dx = i64::from(end.x) - i64::from(start.x);
        let dy = i64::from(end.y) - i64::from(start.y);
        ensure!(
            dx.abs() > dy.abs() && (dx > 0) == matches!(expected, HorizontalOrientation::Upright),
            "{:?}: expected {expected:?} reading orientation, got leading edge ({dx}, {dy})",
            line.text
        );
    }
    Ok(())
}

fn region_scores(
    image: &RgbaImage,
    [l, t, r, b]: [u32; 4],
    bounds: PhysicalRect,
    masks: &[PhysicalQuad],
    ink_threshold: u8,
) -> Result<(f64, f64)> {
    ensure!(
        l < r && r <= image.width() && t < b && b <= image.height(),
        "invalid fixture ink rectangle"
    );
    let (left, top) = (i64::from(bounds.x), i64::from(bounds.y));
    let w = ((left + i64::from(bounds.width)).min(i64::from(r)) - left.max(i64::from(l))).max(0);
    let h = ((top + i64::from(bounds.height)).min(i64::from(b)) - top.max(i64::from(t))).max(0);
    let intersection = (w * h) as f64;
    let union = f64::from(r - l) * f64::from(b - t)
        + f64::from(bounds.width) * f64::from(bounds.height)
        - intersection;
    let background = image.get_pixel(0, 0);
    let mut total = 0;
    let mut covered = 0;
    for y in t..b {
        for x in l..r {
            let pixel = image.get_pixel(x, y);
            if (0..3).any(|channel| background[channel].abs_diff(pixel[channel]) >= ink_threshold) {
                total += 1;
                if masks.iter().any(|mask| contains_pixel_center(mask, x, y)) {
                    covered += 1;
                }
            }
        }
    }
    ensure!(total > 0, "no foreground pixels in fixture ink rectangle");
    Ok((f64::from(covered) / f64::from(total), intersection / union))
}

fn contains_pixel_center(quad: &PhysicalQuad, x: u32, y: u32) -> bool {
    let (x, y) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
    (0..4).all(|i| {
        let a = quad.points[i];
        let b = quad.points[(i + 1) % 4];
        (f64::from(b.x) - f64::from(a.x)) * (y - f64::from(a.y))
            >= (f64::from(b.y) - f64::from(a.y)) * (x - f64::from(a.x))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_protocol::PhysicalPoint;

    fn detection(text: &str, [l, t, r, b]: [i32; 4]) -> OcrLine {
        OcrLine {
            text: text.into(),
            bounds: PhysicalRect {
                x: l,
                y: t,
                width: (r - l) as u32,
                height: (b - t) as u32,
            },
            quad: Some(PhysicalQuad {
                points: [(l, t), (r, t), (r, b), (l, b)].map(|(x, y)| PhysicalPoint { x, y }),
            }),
            confidence_milli: 980,
            ocr_readings_disagree: false,
        }
    }

    #[test]
    fn raw_quality_uses_worker_order_and_preserves_whitespace() {
        let expected = "Élan!\nBas?";
        let lines = [
            detection("Bas?  ", [10, 100, 54, 120]),
            detection("Élan!", [10, 10, 65, 30]),
        ];
        assert_eq!(application_text(&lines), expected);
        let scores = raw_worker_accuracy(expected, &lines);
        assert_eq!(scores["raw_character_edits"], json!(10));
        assert_eq!(scores["reference_characters"], json!(10));
        assert_eq!(scores["raw_character_error_rate"], json!(1.0));
        assert_eq!(scores["whitespace_folded_character_edits"], json!(8));
        assert_eq!(
            scores["whitespace_folded_raw_character_error_rate"],
            json!(0.8)
        );
        assert_eq!(scores["token_recall"], json!(1.0));
        assert_eq!(scores["token_precision"], json!(1.0));
    }

    #[test]
    fn raw_quality_keeps_case_punctuation_and_unicode_characters() {
        let scores = raw_worker_accuracy("É!", &[detection("é?  ", [10, 10, 65, 30])]);
        assert_eq!(scores["reference_characters"], json!(2));
        assert_eq!(scores["raw_character_edits"], json!(4));
        assert_eq!(scores["whitespace_folded_character_edits"], json!(2));
        assert_eq!(scores["matched_tokens"], json!(0));
    }

    #[test]
    fn correct_words_still_fail_if_the_polygon_misses_the_ink_or_masks_the_whole_page() {
        let image = image::load_from_memory(include_bytes!(
            "../../../tests/fixtures/ocr-screen/light-en.png"
        ))
        .unwrap()
        .to_rgba8();
        let wanted = "SayFlex keeps the source text.";
        let expected = [[201, 74, 799, 120]];
        let correct = detection(wanted, [201, 74, 799, 120]);
        assert!(
            check(
                &image,
                std::slice::from_ref(&correct),
                wanted,
                &expected,
                false,
                60,
                &[],
            )
            .is_ok()
        );
        let mut shifted = correct;
        shifted.quad = detection(wanted, [201, 74, 799, 81]).quad;
        assert!(check(&image, &[shifted], wanted, &expected, false, 60, &[]).is_err());
        assert!(
            check(
                &image,
                &[detection(wanted, [0, 0, 1000, 180])],
                wanted,
                &expected,
                false,
                60,
                &[],
            )
            .is_err()
        );
    }

    #[test]
    fn changing_a_number_or_an_expected_word_fails_even_with_exact_geometry() {
        let image = image::load_from_memory(include_bytes!(
            "../../../tests/fixtures/ocr-screen/small-mixed.png"
        ))
        .unwrap()
        .to_rgba8();
        let expected = [[335, 55, 505, 66]];
        let wanted = "Status: готово — build 42";
        for damaged in [
            "Status: готово — build 24",
            "Status: rotoBo — build 42",
            "Status: готово 42",
        ] {
            assert!(
                check(
                    &image,
                    &[detection(damaged, [335, 55, 505, 66])],
                    wanted,
                    &expected,
                    false,
                    60,
                    &[],
                )
                .is_err()
            );
        }
    }

    #[test]
    fn exact_fixture_checks_the_period_as_well_as_words_and_geometry() {
        let image = image::load_from_memory(include_bytes!(
            "../../../tests/fixtures/ocr-screen/light-en.png"
        ))
        .unwrap()
        .to_rgba8();
        let ink = [[201, 74, 799, 120]];
        let full = "SayFlex keeps the source text.";
        let missing_period = detection("SayFlex keeps the source text", [201, 74, 799, 120]);
        assert!(
            check(
                &image,
                std::slice::from_ref(&missing_period),
                full,
                &ink,
                false,
                60,
                &[],
            )
            .is_ok()
        );
        assert!(check(&image, &[missing_period], full, &ink, true, 60, &[]).is_err());
        assert!(
            check(
                &image,
                &[detection(full, [201, 74, 799, 120])],
                full,
                &ink,
                true,
                60,
                &[],
            )
            .is_ok()
        );
    }

    #[test]
    fn identical_text_and_ink_do_not_excuse_a_wrong_orientation() {
        let image = image::load_from_memory(include_bytes!(
            "../../../tests/fixtures/ocr-screen/orientation-zoom-180.png"
        ))
        .unwrap()
        .to_rgba8();
        let text = "ZOOM";
        let ink = [[246, 22, 332, 43]];
        let mut line = detection(text, [246, 22, 332, 43]);
        let upright = HorizontalOrientation::Upright;
        let upside_down = HorizontalOrientation::UpsideDown;

        assert!(check_horizontal_orientation(std::slice::from_ref(&line), upright).is_ok());
        assert!(check_horizontal_orientation(std::slice::from_ref(&line), upside_down).is_err());

        line.quad.as_mut().unwrap().points.rotate_left(2);
        let lines = std::slice::from_ref(&line);
        assert!(check(&image, lines, text, &ink, true, 60, &[]).is_ok());
        assert!(check_horizontal_orientation(lines, upside_down).is_ok());
        assert!(check_horizontal_orientation(lines, upright).is_err());

        line.quad.as_mut().unwrap().points.rotate_left(1);
        let lines = std::slice::from_ref(&line);
        assert!(check_horizontal_orientation(lines, upright).is_err());
        assert!(check_horizontal_orientation(lines, upside_down).is_err());
    }

    #[test]
    fn recorded_detector_padding_still_requires_coverage_of_the_source_ink() {
        let image = image::load_from_memory(include_bytes!(
            "../../../tests/fixtures/ocr-screen/light-en.png"
        ))
        .unwrap()
        .to_rgba8();
        let expected = [[201, 74, 799, 120]];
        let text = "SayFlex keeps the source text.";
        let mut line = detection(text, [170, 40, 830, 154]);
        let recorded = [Some(line.bounds)];
        assert!(
            check(
                &image,
                std::slice::from_ref(&line),
                text,
                &expected,
                true,
                60,
                &[]
            )
            .is_err()
        );
        assert!(
            check(
                &image,
                std::slice::from_ref(&line),
                text,
                &expected,
                true,
                60,
                &recorded
            )
            .is_ok()
        );
        line.quad = detection(text, [201, 74, 799, 81]).quad;
        assert!(check(&image, &[line], text, &expected, true, 60, &recorded).is_err());
    }
}
