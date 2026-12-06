use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use base64::Engine as _;
use image::RgbaImage;
use rust_protocol::{OcrLanguagePolicy, OcrLine};
use thiserror::Error;

mod avatar_icons;
mod homoglyphs;
mod rating_stars;
mod reconstruct;
mod repeated_menu;

pub use homoglyphs::normalize_homoglyphs;

pub use reconstruct::{
    ReconstructedBlock, ReconstructedElement, ReconstructedText, ReconstructedVisualRow,
    is_russian_read_more_label, reconstruct_text, reconstruct_visual_paragraphs,
    reconstruct_visual_rows,
};

#[cfg(feature = "ppocr")]
mod ppocr;

#[cfg(feature = "ppocr")]
pub use ppocr::{PpOcrAdapter, PpOcrModelPaths};

pub const MAX_OCR_IMAGE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrDocument {
    pub lines: Vec<OcrLine>,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum OcrError {
    #[error("OCR request was cancelled")]
    Cancelled,
    #[error("OCR image is invalid")]
    InvalidImage,
    #[error("OCR image exceeds the byte limit")]
    ImageTooLarge,
    #[error("OCR model is unavailable")]
    ModelUnavailable,
    #[error("OCR language is unavailable")]
    LanguageUnavailable,
    #[error("OCR engine failed")]
    Engine,
}

pub trait InferenceAdapter: Send + Sync {
    fn recognize(
        &self,
        image: &RgbaImage,
        language_policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError>;
}

#[derive(Clone)]
pub struct OcrEngine {
    adapter: Arc<dyn InferenceAdapter>,
}

impl OcrEngine {
    #[must_use]
    pub fn new(adapter: Arc<dyn InferenceAdapter>) -> Self {
        Self { adapter }
    }

    pub fn recognize(
        &self,
        image: &RgbaImage,
        language_policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError> {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        if image.width() == 0 || image.height() == 0 {
            return Err(OcrError::InvalidImage);
        }
        let mut document = self
            .adapter
            .recognize(image, language_policy, cancellation)?;
        document.lines.retain(|line| {
            cancellation.is_cancelled() || !rating_stars::is_five_icon_row(image, line)
        });
        if !cancellation.is_cancelled() {
            repeated_menu::omit_confirmed_controls(image, &mut document.lines);
            avatar_icons::omit_picture_fragments(image, &mut document.lines);
        }
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        Ok(document)
    }
}

impl std::fmt::Debug for OcrEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OcrEngine(..)")
    }
}

pub fn decode_rgba_request(
    width: u32,
    height: u32,
    stride: u32,
    rgba_base64: &str,
) -> Result<RgbaImage, OcrError> {
    if width == 0 || height == 0 {
        return Err(OcrError::InvalidImage);
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or(OcrError::ImageTooLarge)?;
    let stride = usize::try_from(stride).map_err(|_| OcrError::ImageTooLarge)?;
    if stride < row_bytes {
        return Err(OcrError::InvalidImage);
    }
    let encoded_bytes = stride
        .checked_mul(usize::try_from(height).map_err(|_| OcrError::ImageTooLarge)?)
        .ok_or(OcrError::ImageTooLarge)?;
    let contiguous_bytes = row_bytes
        .checked_mul(usize::try_from(height).map_err(|_| OcrError::ImageTooLarge)?)
        .ok_or(OcrError::ImageTooLarge)?;
    if encoded_bytes > MAX_OCR_IMAGE_BYTES || contiguous_bytes > MAX_OCR_IMAGE_BYTES {
        return Err(OcrError::ImageTooLarge);
    }
    let expected_base64_len =
        base64::encoded_len(encoded_bytes, true).ok_or(OcrError::ImageTooLarge)?;
    if rgba_base64.len() != expected_base64_len {
        return Err(OcrError::InvalidImage);
    }

    let engine = &base64::engine::general_purpose::STANDARD;
    let mut pixels = vec![0_u8; contiguous_bytes];
    if stride == row_bytes {
        if engine
            .decode_slice(rgba_base64, &mut pixels)
            .map_err(|_| OcrError::InvalidImage)?
            != contiguous_bytes
        {
            return Err(OcrError::InvalidImage);
        }
    } else {
        // Decode into the final image and consume padding with a small
        // reusable buffer. The stride never determines a second allocation.
        let mut decoder = base64::read::DecoderReader::new(rgba_base64.as_bytes(), engine);
        let mut padding = [0; 4096];
        for row in pixels.chunks_exact_mut(row_bytes) {
            decoder
                .read_exact(row)
                .map_err(|_| OcrError::InvalidImage)?;
            let mut remaining = stride - row_bytes;
            while remaining != 0 {
                let length = remaining.min(padding.len());
                decoder
                    .read_exact(&mut padding[..length])
                    .map_err(|_| OcrError::InvalidImage)?;
                remaining -= length;
            }
        }
        if decoder
            .read(&mut padding[..1])
            .map_err(|_| OcrError::InvalidImage)?
            != 0
        {
            return Err(OcrError::InvalidImage);
        }
    }
    RgbaImage::from_raw(width, height, pixels).ok_or(OcrError::InvalidImage)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use image::{Rgba, RgbaImage};
    use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalRect};

    use super::{
        CancellationToken, InferenceAdapter, OcrDocument, OcrEngine, OcrError, decode_rgba_request,
    };

    struct FakeAdapter {
        result: OcrDocument,
    }

    impl InferenceAdapter for FakeAdapter {
        fn recognize(
            &self,
            _image: &RgbaImage,
            _language_policy: &OcrLanguagePolicy,
            _cancellation: &CancellationToken,
        ) -> Result<OcrDocument, OcrError> {
            Ok(self.result.clone())
        }
    }

    fn engine_with(lines: Vec<OcrLine>) -> OcrEngine {
        OcrEngine::new(Arc::new(FakeAdapter {
            result: OcrDocument {
                lines,
                language: Some("en".to_owned()),
            },
        }))
    }

    #[test]
    fn preserves_inference_geometry() {
        let line = OcrLine {
            quad: Some(rust_protocol::PhysicalQuad {
                points: [
                    rust_protocol::PhysicalPoint { x: 10, y: 12 },
                    rust_protocol::PhysicalPoint { x: 90, y: 20 },
                    rust_protocol::PhysicalPoint { x: 85, y: 28 },
                    rust_protocol::PhysicalPoint { x: 10, y: 20 },
                ],
            }),
            text: "fixture".to_owned(),
            bounds: PhysicalRect {
                x: 10,
                y: 12,
                width: 80,
                height: 16,
            },
            confidence_milli: 920,
            ocr_readings_disagree: false,
        };
        let image = RgbaImage::from_pixel(2, 1, Rgba([1, 2, 3, 255]));
        let document = engine_with(vec![line.clone()])
            .recognize(&image, &OcrLanguagePolicy::Auto, &CancellationToken::new())
            .unwrap();
        assert_eq!(document.lines, vec![line]);
    }

    #[test]
    fn only_a_row_of_five_filled_rating_icons_is_removed_from_ocr() {
        let star = [
            "......#.......",
            "......##......",
            "......##......",
            ".....###......",
            ".....####.....",
            "##############",
            "#############.",
            "..##########..",
            "...########...",
            "...#######....",
            "...########...",
            "...###.####...",
            "..###....##...",
            "..##......##..",
        ];
        let asterisk = [
            "....##....",
            ".#..##..#.",
            ".##.##.##.",
            "..######..",
            "....##....",
            "..######..",
            ".##.##.##.",
            ".#..##..#.",
            "....##....",
        ];
        let mut image = RgbaImage::from_pixel(88, 64, Rgba([252, 252, 253, 255]));
        for (top, pitch, glyph) in [(3, 16, star.as_slice()), (27, 11, asterisk.as_slice())] {
            for slot in 0..5 {
                for (y, row) in glyph.iter().enumerate() {
                    for (x, byte) in row.bytes().enumerate() {
                        if byte == b'#' {
                            image.put_pixel(
                                4 + slot * pitch + x as u32,
                                top + y as u32,
                                Rgba([255, 108, 2, 255]),
                            );
                        }
                    }
                }
            }
        }
        let line = |text: &str, y| OcrLine {
            text: text.to_owned(),
            bounds: PhysicalRect {
                x: 1,
                y,
                width: 82,
                height: 20,
            },
            quad: None,
            confidence_milli: 667,
            ocr_readings_disagree: false,
        };
        // Both strings occurred on the same five shapes in the two reviews.
        let ordinary = line("*****", 24);
        let text = line("score: *****", 0);
        for y in 48..55 {
            image.put_pixel(12, y, Rgba([36, 36, 36, 255]));
        }
        image.put_pixel(11, 49, Rgba([36, 36, 36, 255]));
        let digit = OcrLine {
            bounds: PhysicalRect {
                x: 10,
                y: 47,
                width: 4,
                height: 9,
            },
            confidence_milli: 440,
            ..line("1", 47)
        };
        let original = image.clone();
        for reading in ["**", "*****"] {
            let kept = vec![ordinary.clone(), text.clone(), digit.clone()];
            let mut lines = vec![line(reading, 0)];
            lines.extend(kept.clone());
            let document = engine_with(lines)
                .recognize(&image, &OcrLanguagePolicy::Auto, &CancellationToken::new())
                .unwrap();
            assert_eq!(document.lines, kept);
            assert_eq!(image, original);
        }
    }

    // Ink of one 11 × 13 symbol in the low-contrast capture.
    const SOLID_HEXAGON: [&str; 13] = [
        ".....#.....",
        "....###....",
        "...#####...",
        ".#########.",
        "###########",
        "###########",
        "###########",
        "###########",
        "###########",
        "###########",
        "..#######..",
        "...#####...",
        ".....#.....",
    ];

    fn symbol_strip(shape: &[&str], paper: u8, ink: u8) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(91, 22, Rgba([paper, paper, paper, 255]));
        for slot in 0..5 {
            for (y, row) in shape.iter().enumerate() {
                for (x, byte) in row.bytes().enumerate() {
                    if byte == b'#' {
                        image.put_pixel(
                            4 + slot * 18 + x as u32,
                            5 + y as u32,
                            Rgba([ink, ink, ink, 255]),
                        );
                    }
                }
            }
        }
        image
    }

    fn recognize_strip(image: &RgbaImage, reading: &str, confidence_milli: u16) -> Vec<OcrLine> {
        let line = OcrLine {
            text: reading.to_owned(),
            bounds: PhysicalRect {
                x: 0,
                y: 0,
                width: 91,
                height: 22,
            },
            quad: None,
            confidence_milli,
            ocr_readings_disagree: false,
        };
        engine_with(vec![line])
            .recognize(image, &OcrLanguagePolicy::Auto, &CancellationToken::new())
            .unwrap()
            .lines
    }

    #[test]
    fn five_solid_hexagons_are_omitted_for_both_recorded_ocr_readings() {
        for (paper, ink) in [(247, 235), (27, 39)] {
            let image = symbol_strip(&SOLID_HEXAGON, paper, ink);
            let original = image.clone();
            for (reading, score) in [("•••••", 520), ("00000", 998)] {
                assert!(recognize_strip(&image, reading, score).is_empty());
            }
            assert_eq!(recognize_strip(&image, "Code 00000", 998).len(), 1);
            assert_eq!(image, original);
        }
    }

    #[test]
    fn printed_zeroes_round_bullets_and_incomplete_hexagons_are_kept() {
        let zero = [
            // Segoe UI Bold 18 px, thresholded to the same two tones as the symbols.
            "..####...",
            ".#######.",
            "###..###.",
            "###...##.",
            "###...###",
            "##....###",
            "##....###",
            "##....###",
            "###...###",
            "###...##.",
            "###..###.",
            ".######..",
            "..####...",
        ];
        let bullet = [
            "....###....",
            "..#######..",
            ".#########.",
            ".#########.",
            "###########",
            "###########",
            "###########",
            "###########",
            "###########",
            ".#########.",
            ".#########.",
            "..#######..",
            "....###....",
        ];
        let mut hollow = SOLID_HEXAGON;
        hollow[6] = "#####.#####";
        for (shape, reading) in [(&zero, "00000"), (&bullet, "•••••"), (&hollow, "00000")]
        {
            assert_eq!(
                recognize_strip(&symbol_strip(shape, 247, 235), reading, 998).len(),
                1
            );
        }
        let mut incomplete = symbol_strip(&SOLID_HEXAGON, 247, 235);
        incomplete.put_pixel(4 + 4 * 18 + 5, 5, Rgba([247, 247, 247, 255]));
        assert_eq!(recognize_strip(&incomplete, "•••••", 520).len(), 1);
    }

    #[test]
    fn cancellation_wins_before_inference() {
        let token = CancellationToken::new();
        token.cancel();
        let error = engine_with(Vec::new())
            .recognize(&RgbaImage::new(1, 1), &OcrLanguagePolicy::Auto, &token)
            .unwrap_err();
        assert_eq!(error, OcrError::Cancelled);
    }

    #[test]
    fn rejects_invalid_stride_and_dimensions() {
        assert_eq!(
            decode_rgba_request(2, 1, 7, "AAAAAAAAAAA="),
            Err(OcrError::InvalidImage)
        );
        assert_eq!(
            decode_rgba_request(0, 1, 0, ""),
            Err(OcrError::InvalidImage)
        );
    }

    #[test]
    fn rejects_invalid_base64() {
        assert_eq!(
            decode_rgba_request(1, 1, 4, "not base64"),
            Err(OcrError::InvalidImage)
        );
    }

    #[test]
    fn padded_image_decodes_only_visible_pixels_and_requires_the_entire_payload() {
        use base64::Engine as _;

        let engine = base64::engine::general_purpose::STANDARD;
        let pixels = [1, 2, 3, 255, 99, 5, 6, 7, 255, 98, 97];
        let image = decode_rgba_request(1, 1, 11, &engine.encode(pixels)).unwrap();
        assert_eq!(image.into_raw(), [1, 2, 3, 255]);

        let extra = [pixels.as_slice(), &[1]].concat();
        for bytes in [&pixels[..10], extra.as_slice()] {
            let encoded = engine.encode(bytes);
            assert_eq!(encoded.len(), engine.encode(pixels).len());
            assert_eq!(
                decode_rgba_request(1, 1, 11, &encoded),
                Err(OcrError::InvalidImage)
            );
        }
        let rows = engine.encode([1, 2, 3, 255, 99, 5, 6, 7, 255, 98]);
        let image = decode_rgba_request(1, 2, 5, &rows).unwrap();
        assert_eq!(image.into_raw(), [1, 2, 3, 255, 5, 6, 7, 255]);

        let mut malformed_padding = engine.encode(pixels).into_bytes();
        malformed_padding[13] = b'!';
        assert_eq!(
            decode_rgba_request(1, 1, 11, std::str::from_utf8(&malformed_padding).unwrap()),
            Err(OcrError::InvalidImage)
        );
    }

    #[test]
    fn rejects_byte_cap_before_decoding() {
        let width = 65_536;
        let height = 65_536;
        assert_eq!(
            decode_rgba_request(width, height, width * 4, "AAAA"),
            Err(OcrError::ImageTooLarge)
        );
    }

    #[test]
    fn errors_never_contain_source_text_or_pixels() {
        for error in [
            OcrError::InvalidImage,
            OcrError::ImageTooLarge,
            OcrError::ModelUnavailable,
            OcrError::LanguageUnavailable,
            OcrError::Engine,
            OcrError::Cancelled,
        ] {
            let display = error.to_string();
            let debug = format!("{error:?}");
            for secret in ["fixture", "1, 2, 3", "base64"] {
                assert!(!display.contains(secret));
                assert!(!debug.contains(secret));
            }
        }
    }
}
