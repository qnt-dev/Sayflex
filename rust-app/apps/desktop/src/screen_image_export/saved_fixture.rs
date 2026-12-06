use std::io::Cursor;

use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::{BlockCompletion, PhysicalRect, RequestId, ScreenBlockId};

use super::{OverlayCoverage, render_translated_frame};
use crate::screen_result::{ScreenResultBlockSnapshot, ScreenResultSnapshot};

const SOURCE_PNG: &[u8] =
    include_bytes!("../../../../tests/fixtures/screen-export/neighbouring-rows.png");

fn decode_rgba(bytes: &[u8], capture: PhysicalRect) -> RgbaFrame {
    let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let image = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((image.width, image.height), (capture.width, capture.height));
    assert_eq!(image.color_type, png::ColorType::Rgba);
    assert_eq!(image.bit_depth, png::BitDepth::Eight);
    RgbaFrame::try_new(capture, image.width * 4, pixels).unwrap()
}

fn row(
    id: &str,
    source: &str,
    translation: &str,
    top: i32,
    width: u32,
    height: u32,
) -> ScreenResultBlockSnapshot {
    let bounds = PhysicalRect {
        x: 20,
        y: top,
        width,
        height,
    };
    ScreenResultBlockSnapshot {
        block_id: ScreenBlockId::from(id),
        source: source.to_owned(),
        translation: translation.to_owned(),
        completion: BlockCompletion::Completed,
        failure_message: None,
        bounds,
        fragments: vec![bounds],
        quad: None,
        fragment_quads: Vec::new(),
        confidence_milli: 990,
        ocr_readings_disagree: false,
    }
}

#[test]
fn saved_png_replaces_the_middle_label_and_preserves_both_overlapping_neighbours() {
    // The committed fixture has three Aileron 26 px lines at x=22 with ink
    // starting at y=14, 39 and 69. The adjoining OCR boxes overlap the ink.
    let capture = PhysicalRect {
        x: -250,
        y: 80,
        width: 320,
        height: 112,
    };
    let source = std::sync::Arc::new(decode_rgba(SOURCE_PNG, capture));
    let request_id = RequestId::new();
    let snapshot = ScreenResultSnapshot {
        source_uncertain: false,
        route_capabilities: None,
        unavailable_provider: None,
        request_id,
        capture_id: request_id,
        revision: 1,
        crop: Some(source.clone()),
        crop_rect: capture,
        blocks: vec![
            row("shortcut", "API 42 / 80", "API 42 / 80", 12, 129, 31),
            row("action", "Start recording", "Запись", 31, 182, 36),
            row(
                "request",
                "GET /v1/openFile",
                "GET /v1/openFile",
                58,
                211,
                38,
            ),
        ],
        context: Default::default(),
        created_unix_ms: 0,
        expires_unix_ms: u64::MAX,
    };
    let image = std::thread::spawn(move || render_translated_frame(&snapshot, None))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(
        image.coverage,
        OverlayCoverage {
            applied: 1,
            attached: 0,
            total: 3
        }
    );
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("translated.png");
    crate::screenshot_store::save_frame_permanent(&image.frame, &destination).unwrap();
    let saved = decode_rgba(&std::fs::read(destination).unwrap(), capture);
    let paper = source.pixel(0, 0).unwrap();
    let mut new_ink = 0;
    let mut original_tail = 0;
    for y in 0..capture.height {
        for x in 0..capture.width {
            let before = source.pixel(x, y).unwrap();
            let after = saved.pixel(x, y).unwrap();
            if !(10..220).contains(&x) || !(34..69).contains(&y) {
                assert_eq!(after, before, "protected pixel at ({x}, {y})");
            }
            if (20..145).contains(&x) && (36..66).contains(&y) && before == paper && after[0] < 120
            {
                new_ink += 1;
            }
            // The last 'g' descends inside the unchanged HTTP row's OCR box.
            if (180..205).contains(&x) && (58..63).contains(&y) && before[0] < 200 {
                original_tail += 1;
                assert_eq!(after, paper, "unremoved source descender at ({x}, {y})");
            }
        }
    }
    assert_eq!(
        original_tail, 36,
        "the fixture must exercise the overlapping ink"
    );
    assert!(
        new_ink >= 30,
        "the saved PNG must draw the translated label in its row"
    );
}
