use std::{
    fs::File,
    io::{BufReader, Write},
    path::PathBuf,
    sync::Arc,
};

use rust_ocr_engine::reconstruct_text;
use rust_platform_windows::screen_capture::{MAX_CAPTURE_BYTES, RgbaFrame};
use rust_protocol::{OcrLine, OcrWorkerEvent, PhysicalRect, RequestId, ScreenTextBlock};
use serde::Serialize;

use super::{MIN_ADMITTED_OCR_CONFIDENCE_MILLI, ScreenTranslationDocument, screen_blocks_from_ocr};
use crate::{screenshot_store::ScreenshotMetadata, source_context::ContextCollector};

#[derive(Serialize)]
struct Receipt {
    // Accepts the same source fields as the saved-result PNG rendering probe.
    #[serde(flatten)]
    source: ScreenshotMetadata,
    geometry_template_request_id: RequestId,
    raw_line_count: usize,
    raw_lines: Vec<OcrLine>,
    source_block_count: usize,
    machine_input_block_count: usize,
    machine_input_blocks: Vec<ScreenTextBlock>,
    reconstructed_text: String,
}

/// Rebuild the initial desktop document from a recorded Recognized event.
/// Input metadata supplies capture geometry/context, never block grouping or translations.
#[test]
#[ignore = "explicit local OCR event, source metadata, original PNG and output path required"]
fn reconstruct_recorded_screen_document() {
    let path = |key| PathBuf::from(std::env::var_os(key).expect(key));
    let event: OcrWorkerEvent = serde_json::from_reader(BufReader::new(
        File::open(path("SAYFLEX_SCREEN_RAW_OCR")).expect("read OCR event"),
    ))
    .expect("decode OCR event");
    let OcrWorkerEvent::Recognized {
        request_id, lines, ..
    } = event
    else {
        panic!("expected an OCR Recognized event");
    };
    let mut source: ScreenshotMetadata = serde_json::from_reader(BufReader::new(
        File::open(path("SAYFLEX_SCREEN_SOURCE_GEOMETRY")).expect("read capture metadata"),
    ))
    .expect("decode capture metadata");
    let rect = PhysicalRect {
        x: source.crop_x,
        y: source.crop_y,
        width: source.width,
        height: source.height,
    };
    let mut reader = png::Decoder::new(BufReader::new(
        File::open(path("SAYFLEX_SCREEN_SOURCE_PNG")).expect("read original PNG"),
    ))
    .read_info()
    .expect("read PNG header");
    let size = reader.output_buffer_size().expect("PNG buffer size");
    assert!(size <= MAX_CAPTURE_BYTES);
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels).expect("decode original PNG");
    assert_eq!((info.width, info.height), (rect.width, rect.height));
    assert_eq!(
        (info.color_type, info.bit_depth),
        (png::ColorType::Rgba, png::BitDepth::Eight)
    );
    pixels.truncate(info.buffer_size());
    let frame = RgbaFrame::try_new(rect, rect.width.checked_mul(4).unwrap(), pixels)
        .expect("valid captured frame");

    let rebuilt = reconstruct_text(&lines, MIN_ADMITTED_OCR_CONFIDENCE_MILLI)
        .expect("recorded OCR has admitted text");
    let context = ContextCollector::attach_nearby_text(source.context, &rebuilt.text);
    let document = ScreenTranslationDocument::new(
        request_id,
        Arc::new(frame),
        screen_blocks_from_ocr(rebuilt.elements),
        context,
        source.created_unix_ms,
        source.expires_unix_ms,
    )
    .expect("build production document");
    let machine_input_blocks = document.machine_input_blocks();
    let geometry_template_request_id = source.request_id;
    source.request_id = request_id;
    source.revision = document.revision();
    source.checkpoint_blocks = None;
    source.context = document.context.clone();
    source.blocks = document.source_blocks();
    source.translations.clear();
    let receipt = Receipt {
        raw_line_count: lines.len(),
        raw_lines: lines,
        source_block_count: source.blocks.len(),
        machine_input_block_count: machine_input_blocks.len(),
        machine_input_blocks,
        geometry_template_request_id,
        source,
        reconstructed_text: rebuilt.text,
    };
    let bytes = serde_json::to_vec_pretty(&receipt).expect("serialize document and machine input");
    File::create_new(path("SAYFLEX_SCREEN_REBUILT_DOCUMENT"))
        .expect("create fresh output")
        .write_all(&bytes)
        .expect("write reconstruction receipt");
    eprintln!(
        "Reconstructed {} OCR lines into {} source blocks and {} machine input blocks",
        receipt.raw_line_count, receipt.source_block_count, receipt.machine_input_block_count
    );
}

#[test]
fn a_tight_three_row_list_item_keeps_its_recorded_polygons() {
    use rust_protocol::{PhysicalPoint, PhysicalQuad};
    // Use nonparallel detector edges at the borderline line spacing of the keyboard capture.
    let raw = [
        (
            "5. This supports users from",
            (32, 217, 975, 23),
            [(32, 217), (1007, 217), (1007, 240), (32, 240)],
        ),
        (
            "designers to gamers and",
            (32, 233, 994, 24),
            [(32, 234), (1026, 233), (1026, 256), (32, 257)],
        ),
        (
            "detachable USB-C devices.",
            (33, 249, 250, 22),
            [(33, 249), (283, 250), (283, 271), (33, 269)],
        ),
        (
            "Differences:",
            (33, 265, 99, 22),
            [(34, 265), (132, 268), (131, 287), (33, 284)],
        ),
    ]
    .map(|(text, (x, y, width, height), points)| OcrLine {
        text: text.into(),
        bounds: PhysicalRect {
            x,
            y,
            width,
            height,
        },
        quad: Some(PhysicalQuad {
            points: points.map(|(x, y)| PhysicalPoint { x, y }),
        }),
        confidence_milli: 980,
        ocr_readings_disagree: false,
    });
    let rebuilt = reconstruct_text(&raw, MIN_ADMITTED_OCR_CONFIDENCE_MILLI).unwrap();
    let blocks = screen_blocks_from_ocr(rebuilt.elements);
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0].source_text,
        "5. This supports users from designers to gamers and detachable USB-C devices."
    );
    assert_eq!(
        blocks[0].fragments,
        raw[..3].iter().map(|l| l.bounds).collect::<Vec<_>>()
    );
    assert_eq!(
        blocks[0].fragment_quads,
        raw[..3].iter().map(|l| l.quad.unwrap()).collect::<Vec<_>>()
    );
    assert_eq!(blocks[1].source_text, "Differences:");
}
