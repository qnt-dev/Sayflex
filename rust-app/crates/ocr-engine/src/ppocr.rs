use std::{
    collections::HashMap,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use image::RgbaImage;
use oar_ocr::oarocr::{EdgeProcessor, TextCroppingProcessor};
use oar_ocr_core::{
    core::{
        config::{OrtExecutionProvider, OrtSessionConfig},
        constants::{DEFAULT_MAX_IMG_WIDTH, DEFAULT_REC_IMAGE_SHAPE},
        traits::{
            OrtConfigurable,
            adapter::{AdapterBuilder, ModelAdapter},
            task::ImageTaskInput,
        },
    },
    domain::{
        adapters::{
            TextDetectionAdapter, TextDetectionAdapterBuilder, TextLineOrientationAdapter,
            TextLineOrientationAdapterBuilder, TextRecognitionAdapter,
            TextRecognitionAdapterBuilder,
        },
        tasks::{TextDetectionConfig, TextRecognitionOutput},
    },
    processors::{BoundingBox, LimitType, sort_quad_boxes},
};
use rust_protocol::{OcrLanguagePolicy, OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

use crate::reconstruct::{is_russian_read_more_label, quad_bounds};
use crate::{CancellationToken, InferenceAdapter, OcrDocument, OcrError};

mod caption_icon;
mod content_window;
mod emphatic_case;
mod extended_latin;
mod hyphenated_case;
mod isolated_row_reread;
mod line_orientation;
mod missing_lines;
mod mixed_word_geometry;
mod native_tiles;
mod neighbour_ink;
mod operator_gap;
mod quantity_prefix;
mod quoted_name_geometry;
mod reaction_count;
mod small_line;

#[derive(Debug, Clone)]
pub struct PpOcrModelPaths {
    root: PathBuf,
}

impl PpOcrModelPaths {
    #[must_use]
    pub fn from_bundle_root(root: PathBuf) -> Self {
        Self { root }
    }

    fn detector(&self) -> PathBuf {
        self.root
            .join("detector")
            .join("ch_PP-OCRv5_det_mobile.onnx")
    }

    fn recognizer(&self, family: ModelFamily) -> PathBuf {
        self.root.join("recognizers").join(family.recognizer_name())
    }

    fn dictionary(&self, family: ModelFamily) -> PathBuf {
        self.root
            .join("dictionaries")
            .join(family.dictionary_name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ModelFamily {
    English,
    Latin,
    EasternSlavic,
    ChineseGeneral,
    Korean,
    Devanagari,
    Arabic,
}

impl ModelFamily {
    const ALL: [Self; 7] = [
        Self::English,
        Self::Latin,
        Self::EasternSlavic,
        Self::ChineseGeneral,
        Self::Korean,
        Self::Devanagari,
        Self::Arabic,
    ];

    fn for_language(language: &str) -> Option<Self> {
        match language_base(language).to_ascii_lowercase().as_str() {
            "en" => Some(Self::English),
            "es" | "pt" | "de" | "fr" | "it" | "cs" | "pl" | "tr" | "sk" | "sl" | "nl" | "da"
            | "no" | "nb" | "nn" | "sv" | "fi" | "hu" | "ro" | "vi" | "hr" | "id" | "et" | "lt"
            | "lv" => Some(Self::Latin),
            "ru" | "uk" | "be" => Some(Self::EasternSlavic),
            "zh" | "ja" => Some(Self::ChineseGeneral),
            "ko" => Some(Self::Korean),
            "hi" => Some(Self::Devanagari),
            "ar" => Some(Self::Arabic),
            _ => None,
        }
    }

    fn recognizer_name(self) -> &'static str {
        match self {
            Self::English => "en_PP-OCRv5_rec_mobile.onnx",
            Self::Latin => "latin_PP-OCRv5_rec_mobile.onnx",
            Self::EasternSlavic => "eslav_PP-OCRv5_rec_mobile.onnx",
            Self::ChineseGeneral => "ch_PP-OCRv5_rec_mobile.onnx",
            Self::Korean => "korean_PP-OCRv5_rec_mobile.onnx",
            Self::Devanagari => "devanagari_PP-OCRv5_rec_mobile.onnx",
            Self::Arabic => "arabic_PP-OCRv5_rec_mobile.onnx",
        }
    }

    fn dictionary_name(self) -> &'static str {
        match self {
            Self::English => "ppocrv5_en_dict.txt",
            Self::Latin => "ppocrv5_latin_dict.txt",
            Self::EasternSlavic => "ppocrv5_eslav_dict.txt",
            Self::ChineseGeneral => "ppocrv5_dict.txt",
            Self::Korean => "ppocrv5_korean_dict.txt",
            Self::Devanagari => "ppocrv5_devanagari_dict.txt",
            Self::Arabic => "ppocrv5_arabic_dict.txt",
        }
    }
}

pub struct PpOcrAdapter {
    detector: TextDetectionAdapter,
    orientation: Option<TextLineOrientationAdapter>,
    recognizers: Mutex<HashMap<ModelFamily, TextRecognitionAdapter>>,
    paths: PpOcrModelPaths,
}

impl std::fmt::Debug for PpOcrAdapter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PpOcrAdapter")
            .field(
                "loaded_recognizer_count",
                &self
                    .recognizers
                    .lock()
                    .map(|recognizers| recognizers.len())
                    .unwrap_or_default(),
            )
            .finish()
    }
}

/// A panic during recognition also leaves the session of that recognizer
/// unusable. Load the recognizers again instead of failing every later request.
fn lock_recognizers<T>(
    recognizers: &Mutex<HashMap<ModelFamily, T>>,
) -> MutexGuard<'_, HashMap<ModelFamily, T>> {
    recognizers.lock().unwrap_or_else(|poisoned| {
        recognizers.clear_poison();
        let mut recognizers = poisoned.into_inner();
        recognizers.clear();
        recognizers
    })
}

#[derive(Debug, Clone)]
struct CroppedLine {
    bounds: BoundingBox,
    image: Arc<image::RgbImage>,
}

/// One family's reading of every detected line, in detection order. `None`
/// where the family read nothing.
#[derive(Debug, Clone)]
struct FamilyRecognition {
    lines: Vec<Option<OcrLine>>,
    average_confidence: f32,
}

const ROTATION_RETRY_CONFIDENCE_MILLI: u16 = 800;
const ROTATION_NONLETTER_RETRY_CONFIDENCE_MILLI: u16 = 600;
const ROTATION_ACCEPT_CONFIDENCE_MILLI: u16 = 900;
const ROTATION_CONFIDENCE_GAIN_MILLI: u16 = 120;
const WORD_REREAD_LIMIT: usize = 16;
const MAX_LINES_PER_BATCH: usize = 16;
const DISPUTED_LINE_MIN_CONFIDENCE: u16 = 750;
const DISPUTED_LINE_MAX_DIFFERENCE: u16 = 60;
const CONFIRMED_WORD_MIN_CONFIDENCE: u16 = 930;
const CONFIRMED_WORD_MARGIN: u16 = 60;
const SCRIPT_RECOVERY_MIN_CONFIDENCE: u16 = 900;
const SCRIPT_RECOVERY_FAMILIES: [ModelFamily; 5] = [
    ModelFamily::EasternSlavic,
    ModelFamily::ChineseGeneral,
    ModelFamily::Korean,
    ModelFamily::Devanagari,
    ModelFamily::Arabic,
];

/// Longest image side the text detector works at. Larger images are scaled
/// down to it before detection. At 960 a 2152x1037 web page lost its small
/// letter-spaced captions ("LATEST NEWS", "VIEW ALL", "DOWNLOAD ON STEAM");
/// 2560 finds them for about 0.25 s more on the build machine (two languages).
pub const DETECTION_SIDE_LIMIT: u32 = 2560;

impl PpOcrAdapter {
    pub fn load(paths: &PpOcrModelPaths) -> Result<Self, OcrError> {
        Self::load_with_detector(paths, detector_config(DETECTION_SIDE_LIMIT))
    }

    fn load_with_detector(
        paths: &PpOcrModelPaths,
        detector_config: TextDetectionConfig,
    ) -> Result<Self, OcrError> {
        let detector = paths.detector();
        if !detector.is_file() {
            return Err(OcrError::ModelUnavailable);
        }
        for family in ModelFamily::ALL {
            let recognizer = paths.recognizer(family);
            let dictionary = paths.dictionary(family);
            if !recognizer.is_file() || !dictionary.is_file() {
                return Err(OcrError::ModelUnavailable);
            }
        }
        let detector = TextDetectionAdapterBuilder::new()
            .with_config(detector_config)
            .build(detector)
            .map_err(|_| OcrError::Engine)?;
        let orientation = TextLineOrientationAdapterBuilder::new()
            .with_config(line_orientation::config())
            .build(
                paths
                    .root
                    .join("orientation/pp-lcnet_x0_25_textline_ori.onnx"),
            )
            .ok();
        Ok(Self {
            detector,
            orientation,
            recognizers: Mutex::new(HashMap::new()),
            paths: paths.clone(),
        })
    }

    fn detect_lines(
        &self,
        image: &image::RgbImage,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CroppedLine>, OcrError> {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        self.detect_shared_lines(Arc::new(image.clone()), cancellation)
    }

    fn detect_shared_lines(
        &self,
        image: Arc<image::RgbImage>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CroppedLine>, OcrError> {
        self.detect_selected_lines(image, cancellation, |_| true)
    }

    fn detect_selected_lines(
        &self,
        image: Arc<image::RgbImage>,
        cancellation: &CancellationToken,
        accept_box: impl FnMut(&BoundingBox) -> bool,
    ) -> Result<Vec<CroppedLine>, OcrError> {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let detection = self
            .detector
            .execute(
                ImageTaskInput::from_arc_images(vec![Arc::clone(&image)]),
                None,
            )
            .map_err(|_| OcrError::Engine)?;
        let mut boxes = sort_quad_boxes(
            &detection
                .detections
                .into_iter()
                .next()
                .unwrap_or_default()
                .into_iter()
                .map(|detection| detection.bbox)
                .collect::<Vec<_>>(),
        );
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        boxes.retain(accept_box);
        if boxes.is_empty() {
            return Ok(Vec::new());
        }
        let crops = TextCroppingProcessor::new(true)
            .process((image, boxes.clone()))
            .map_err(|_| OcrError::Engine)?;
        Ok(boxes
            .into_iter()
            .zip(crops)
            .filter_map(|(bounds, image)| image.map(|image| CroppedLine { bounds, image }))
            .collect())
    }

    fn recognize_family(
        &self,
        family: ModelFamily,
        crops: &[CroppedLine],
        image_width: u32,
        image_height: u32,
        cancellation: &CancellationToken,
    ) -> Result<FamilyRecognition, OcrError> {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        if crops.is_empty() {
            return Ok(FamilyRecognition {
                lines: Vec::new(),
                average_confidence: -1.0,
            });
        }
        let readings = self.read_images(
            family,
            crops.iter().map(|crop| Arc::clone(&crop.image)).collect(),
            cancellation,
        )?;
        let lines = crops
            .iter()
            .zip(readings)
            .map(|(crop, (text, confidence))| {
                (!text.is_empty()).then(|| OcrLine {
                    text,
                    bounds: bounds_for(&crop.bounds, image_width, image_height),
                    quad: quad_for(&crop.bounds, image_width, image_height),
                    confidence_milli: confidence_milli(Some(confidence)),
                    ocr_readings_disagree: false,
                })
            })
            .collect::<Vec<_>>();
        let read = lines.iter().flatten().collect::<Vec<_>>();
        let average_confidence = if read.is_empty() {
            -1.0
        } else {
            read.iter()
                .map(|line| f32::from(line.confidence_milli) / 1000.0)
                .sum::<f32>()
                / read.len() as f32
        };
        Ok(FamilyRecognition {
            lines,
            average_confidence,
        })
    }

    /// Reuse the detector's geometry. Other writing systems can fill empty
    /// positions, but their recognition confidence never competes with text
    /// already read in a preferred family.
    fn recover_missing_script_lines(
        &self,
        crops: &[CroppedLine],
        preferred: &[(String, ModelFamily)],
        lines: &mut [Option<(ModelFamily, OcrLine)>],
        image_size: (u32, u32),
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let (indices, missing_crops): (Vec<_>, Vec<_>) = crops
            .iter()
            .zip(lines.iter())
            .enumerate()
            .filter(|(_, (_, result))| {
                result
                    .as_ref()
                    .is_none_or(|(_, line)| line.text.trim().is_empty())
            })
            .map(|(index, (crop, _))| (index, crop.clone()))
            .unzip();
        if indices.is_empty() {
            return Ok(());
        }
        let mut readings = Vec::new();
        for family in SCRIPT_RECOVERY_FAMILIES {
            if preferred.iter().any(|(_, existing)| *existing == family) {
                continue;
            }
            let mut reading = match self.recognize_family(
                family,
                &missing_crops,
                image_size.0,
                image_size.1,
                cancellation,
            ) {
                Ok(reading) => reading,
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                // A missing auxiliary recognizer must not discard the
                // successful part of the result.
                Err(_) => continue,
            };
            for slot in &mut reading.lines {
                if slot
                    .as_ref()
                    .is_some_and(|line| !is_recovered_script_line(family, line))
                {
                    *slot = None;
                }
            }
            readings.push((family, reading));
        }
        let (mut recovered, _) = best_reading_per_line(&readings, indices.len());
        if preferred
            .iter()
            .any(|(_, family)| *family == ModelFamily::English)
            && !preferred
                .iter()
                .any(|(_, family)| *family == ModelFamily::Latin)
        {
            self.recover_unread_latin_lines(
                &missing_crops,
                &mut recovered,
                image_size,
                cancellation,
            )?;
        }
        for (index, result) in indices.into_iter().zip(recovered) {
            if result.is_some() {
                lines[index] = result;
            }
        }
        Ok(())
    }

    fn recover_unread_latin_lines(
        &self,
        crops: &[CroppedLine],
        recovered: &mut [Option<(ModelFamily, OcrLine)>],
        (width, height): (u32, u32),
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        // The narrow English alphabet can miss a line entirely. Try the Latin
        // model on at most one batch still unread after specific script recovery.
        let (crops, slots): (Vec<_>, Vec<_>) = crops
            .iter()
            .zip(recovered)
            .filter(|(_, result)| result.is_none())
            .take(MAX_LINES_PER_BATCH)
            .map(|(crop, result)| (crop.clone(), result))
            .unzip();
        if crops.is_empty() {
            return Ok(());
        }
        let reading =
            match self.recognize_family(ModelFamily::Latin, &crops, width, height, cancellation) {
                Ok(reading) => reading,
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(_) => return Ok(()),
            };
        for (slot, line) in slots.into_iter().zip(reading.lines) {
            if let Some(line) = line.filter(is_recovered_latin_line) {
                *slot = Some((ModelFamily::Latin, line));
            }
        }
        Ok(())
    }

    /// Text and confidence for each image, read with one family's model.
    fn read_images(
        &self,
        family: ModelFamily,
        images: Vec<Arc<image::RgbImage>>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, f32)>, OcrError> {
        let mut recognizers = lock_recognizers(&self.recognizers);
        if let std::collections::hash_map::Entry::Vacant(entry) = recognizers.entry(family) {
            let dictionary = std::fs::read_to_string(self.paths.dictionary(family))
                .map_err(|_| OcrError::ModelUnavailable)?;
            let recognizer = TextRecognitionAdapterBuilder::new()
                .model_input_shape(DEFAULT_REC_IMAGE_SHAPE)
                .character_dict(dictionary.lines().map(str::to_owned).collect())
                // The explicit CPU provider releases temporary buffers between
                // requests instead of retaining an arena for each language.
                .with_ort_config(
                    OrtSessionConfig::new()
                        .with_execution_providers(vec![OrtExecutionProvider::CPU])
                        .with_log_severity_level(3),
                )
                .build(self.paths.recognizer(family))
                .map_err(|_| OcrError::Engine)?;
            entry.insert(recognizer);
        }
        // Each result still goes back to its original detection index.
        let adapter = recognizers.get(&family).ok_or(OcrError::Engine)?;
        let mut readings = vec![(String::new(), 0.0); images.len()];
        let mut images: Vec<_> = images.into_iter().enumerate().collect();
        if images.len() > MAX_LINES_PER_BATCH {
            images.sort_by_key(|(_, image)| {
                u64::from(image.width()) * 256 / u64::from(image.height().max(1))
            });
        }
        let chunks = images.chunks_mut(MAX_LINES_PER_BATCH).flat_map(|batch| {
            split_recognition_batch(batch, |(_, image)| {
                recognition_tensor_width(image.dimensions())
            })
        });
        for chunk in chunks.filter(|chunk| !chunk.is_empty()) {
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            let input = chunk.iter().map(|(_, image)| Arc::clone(image)).collect();
            let recognition: TextRecognitionOutput = adapter
                .execute(ImageTaskInput::from_arc_images(input), None)
                .map_err(|_| OcrError::Engine)?;
            if cancellation.is_cancelled() {
                return Err(OcrError::Cancelled);
            }
            for ((index, _), (text, confidence)) in chunk
                .iter()
                .zip(recognition.texts.iter().zip(recognition.scores.iter()))
            {
                readings[*index] = (
                    crate::normalize_homoglyphs(&postprocess_text(family, text)),
                    *confidence,
                );
            }
        }
        Ok(readings)
    }

    fn reread_disputed_words(
        &self,
        crops: &[CroppedLine],
        candidates: &[(ModelFamily, FamilyRecognition)],
        selected: &mut [Option<(ModelFamily, OcrLine)>],
        cancellation: &CancellationToken,
    ) -> Result<Vec<Option<usize>>, OcrError> {
        let WordRereads {
            disputes,
            mut first_disputed_byte,
        } = prepare_word_rereads(crops, candidates, selected, cancellation)?;
        if disputes.is_empty() {
            return Ok(first_disputed_byte);
        }
        let mut results = vec![[None, None]; disputes.len()];
        for family in [
            ModelFamily::English,
            ModelFamily::Latin,
            ModelFamily::EasternSlavic,
        ] {
            let group = disputes
                .iter()
                .enumerate()
                .filter_map(|(index, dispute)| {
                    dispute
                        .families
                        .iter()
                        .position(|&item| item == family)
                        .map(|slot| (index, slot))
                })
                .collect::<Vec<_>>();
            if group.is_empty() {
                continue;
            }
            let images = group
                .iter()
                .map(|(index, _)| Arc::clone(&disputes[*index].image))
                .collect();
            match self.read_images(family, images, cancellation) {
                Ok(readings) => {
                    for ((index, slot), (text, confidence)) in group.into_iter().zip(readings) {
                        results[index][slot] = Some((text, confidence_milli(Some(confidence))));
                    }
                }
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(_) => {}
            }
        }
        for (dispute, readings) in disputes.into_iter().zip(results) {
            let [Some(original), Some(alternative)] = readings else {
                continue;
            };
            if let Some((_, row)) = selected[dispute.line_index].as_mut() {
                resolve_word_reread(row, dispute.range, &dispute.word, &original, &alternative);
                if !row.ocr_readings_disagree {
                    first_disputed_byte[dispute.line_index] = None;
                }
            }
        }
        Ok(first_disputed_byte)
    }

    fn separate_inline_read_more(
        &self,
        crop: &CroppedLine,
        family: ModelFamily,
        line: &OcrLine,
        first_disputed_byte: Option<usize>,
        cancellation: &CancellationToken,
    ) -> Result<Option<[OcrLine; 2]>, OcrError> {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        if !matches!(family, ModelFamily::English | ModelFamily::Latin)
            || line.text.split_whitespace().take(4).count() < 4
        {
            return Ok(None);
        }
        let Some(split) = inline_blue_tail_split(&crop.image) else {
            return Ok(None);
        };
        let width = crop.image.width();
        let height = crop.image.height();
        let Some([body_quad, label_quad]) = line
            .quad
            .and_then(|quad| split_reading_quad(quad, split, width))
        else {
            return Ok(None);
        };

        let label_crop =
            image::imageops::crop_imm(crop.image.as_ref(), split, 0, width - split, height);
        let label = self.read_images(
            ModelFamily::EasternSlavic,
            vec![Arc::new(label_crop.to_image())],
            cancellation,
        )?;
        let [(label, label_confidence)] = label.as_slice() else {
            return Ok(None);
        };
        let label_confidence = confidence_milli(Some(*label_confidence));
        if !is_russian_read_more_label(label) || label_confidence < 900 {
            return Ok(None);
        }

        let body_crop = image::imageops::crop_imm(crop.image.as_ref(), 0, 0, split, height);
        let body = self.read_images(family, vec![Arc::new(body_crop.to_image())], cancellation)?;
        let [(body, body_confidence)] = body.as_slice() else {
            return Ok(None);
        };
        let body_confidence = confidence_milli(Some(*body_confidence));
        if body_confidence < 650 {
            return Ok(None);
        }
        let Some(confirmed_body) = confirmed_review_body(&line.text, body.trim()) else {
            return Ok(None);
        };
        let confidence_milli = if confirmed_body == body.trim() {
            body_confidence
        } else {
            body_confidence.min(line.confidence_milli)
        };
        Ok(Some([
            OcrLine {
                text: confirmed_body.to_owned(),
                bounds: quad_bounds(body_quad),
                quad: Some(body_quad),
                confidence_milli,
                ocr_readings_disagree: first_disputed_byte
                    .is_some_and(|start| start < confirmed_body.len()),
            },
            OcrLine {
                text: label.trim().to_owned(),
                bounds: quad_bounds(label_quad),
                quad: Some(label_quad),
                confidence_milli: label_confidence,
                ocr_readings_disagree: false,
            },
        ]))
    }

    fn recover_leading_slash(
        &self,
        crop: &CroppedLine,
        family: ModelFamily,
        line: &mut OcrLine,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        // The left edge must be the beginning of this reading. A rotated retry
        // may have read the other end of a tall crop.
        if family == ModelFamily::Arabic
            || is_tall(&crop.bounds)
            || !line.text.starts_with(char::is_alphabetic)
        {
            return Ok(());
        }
        let Some((slash, width)) = leading_slash_crop(&crop.image) else {
            return Ok(());
        };
        let prefix =
            image::imageops::crop_imm(crop.image.as_ref(), 0, 0, width, crop.image.height());
        let readings = self.read_images(family, vec![Arc::new(prefix.to_image())], cancellation)?;
        if let [(short, score)] = readings.as_slice()
            && confidence_milli(Some(*score)) >= 900
            && confirmed_slash_prefix(&line.text, slash, short)
        {
            line.text.insert(0, slash);
            line.confidence_milli = line.confidence_milli.min(confidence_milli(Some(*score)));
        }
        Ok(())
    }

    fn reread_reaction_count(
        &self,
        source: &RgbaImage,
        rgb: &image::RgbImage,
        family: ModelFamily,
        line: &mut OcrLine,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        let Some((bounds, suffix)) =
            reaction_count::count_bounds(source, line).zip(line.text.trim().strip_prefix('1'))
        else {
            return Ok(());
        };
        let crop = image::imageops::crop_imm(
            rgb,
            bounds.x as u32,
            bounds.y as u32,
            bounds.width,
            bounds.height,
        );
        let readings = self.read_images(family, vec![Arc::new(crop.to_image())], cancellation)?;
        if let [(text, confidence)] = readings.as_slice()
            && text == suffix
            && confidence_milli(Some(*confidence)) >= CONFIRMED_WORD_MIN_CONFIDENCE
        {
            line.text.clone_from(text);
            line.confidence_milli = confidence_milli(Some(*confidence));
            line.bounds = bounds;
            let (x, y) = (bounds.x, bounds.y);
            let (right, bottom) = (x + bounds.width as i32, y + bounds.height as i32);
            line.quad = Some(PhysicalQuad {
                points: [
                    PhysicalPoint { x, y },
                    PhysicalPoint { x: right, y },
                    PhysicalPoint {
                        x: right,
                        y: bottom,
                    },
                    PhysicalPoint { x, y: bottom },
                ],
            });
        }
        Ok(())
    }

    fn reread_quoted_name(
        &self,
        crop: &CroppedLine,
        family: ModelFamily,
        line: &mut OcrLine,
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        if family == ModelFamily::Arabic || is_tall(&crop.bounds) {
            return Ok(());
        }
        let Some(span) = quoted_file_span(&line.text) else {
            return Ok(());
        };
        let Some(x) =
            quoted_name_geometry::quoted_name_x_range(&crop.image, &line.text, span.clone())
        else {
            return Ok(());
        };
        let pixels = image::imageops::crop_imm(
            crop.image.as_ref(),
            x.start,
            0,
            x.end - x.start,
            crop.image.height(),
        );
        let word = Arc::new(pixels.to_image());
        let first = self.read_images(family, vec![Arc::clone(&word)], cancellation)?;
        let inner = span.start + 1..span.end - 1;
        let Some((candidate, confidence)) =
            confirmed_filename_reading(&line.text[inner.clone()], &first)
        else {
            return Ok(());
        };
        let second_family = if family == ModelFamily::English {
            ModelFamily::Latin
        } else {
            ModelFamily::English
        };
        let second = self.read_images(second_family, vec![word], cancellation)?;
        if let Some((verified, second_confidence)) =
            confirmed_filename_reading(&line.text[inner.clone()], &second)
            && verified == candidate
        {
            line.text.replace_range(inner, candidate);
            line.confidence_milli = line.confidence_milli.min(confidence).min(second_confidence);
        }
        Ok(())
    }

    /// Weak rectified crops may have the reading axes turned by 180 degrees.
    /// Keep both the original screen bounds and the direction of the crop we
    /// ultimately read so downstream ink repair uses the same coordinates.
    fn retry_rotated_lines(
        &self,
        crops: &mut [CroppedLine],
        primary: &[ModelFamily],
        lines: &mut [Option<(ModelFamily, OcrLine)>],
        disputed_bytes: &mut [Option<usize>],
        image_size: (u32, u32),
        cancellation: &CancellationToken,
    ) -> Result<(), OcrError> {
        use line_orientation::RotationEvidence;

        let candidates = match &self.orientation {
            Some(model) => line_orientation::rotation_candidates(
                model,
                crops,
                |index| {
                    lines[index].as_ref().is_some_and(|(family, line)| {
                        !line.ocr_readings_disagree
                            && conflicting_rotation_label(*family, line).is_some()
                    })
                },
                cancellation,
            )?,
            None => HashMap::new(),
        };
        let rotated = crops
            .iter()
            .zip(lines.iter())
            .enumerate()
            .filter_map(|(index, (crop, reading))| {
                let (image, evidence) = match candidates.get(&index) {
                    Some(candidate) => (Arc::clone(&candidate.image), Some(candidate.evidence)),
                    None if needs_rotation_retry(printed_line(reading)) => (
                        Arc::new(image::imageops::rotate180(crop.image.as_ref())),
                        None,
                    ),
                    None => return None,
                };
                Some((
                    (index, evidence),
                    CroppedLine {
                        bounds: crop.bounds.clone(),
                        image,
                    },
                ))
            })
            .collect::<Vec<_>>();
        if rotated.is_empty() {
            return Ok(());
        }
        let mut replacements: Vec<Option<(ModelFamily, OcrLine)>> = vec![None; lines.len()];
        for family in primary.iter().copied().chain(
            SCRIPT_RECOVERY_FAMILIES
                .into_iter()
                .filter(|family| !primary.contains(family)),
        ) {
            let preferred = primary.contains(&family);
            let (indices, samples): (Vec<_>, Vec<_>) = rotated
                .iter()
                .filter(|((index, evidence), _)| {
                    if *evidence == Some(RotationEvidence::ConflictingUpright) {
                        return lines[*index]
                            .as_ref()
                            .is_some_and(|(selected, _)| *selected == family);
                    }
                    preferred
                        || (*evidence == Some(RotationEvidence::Confirmed)
                            && replacements[*index].is_none())
                        || printed_line(&lines[*index]).is_none()
                })
                .cloned()
                .unzip();
            if indices.is_empty() {
                continue;
            }
            let reading = match self.recognize_family(
                family,
                &samples,
                image_size.0,
                image_size.1,
                cancellation,
            ) {
                Ok(reading) => reading,
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Err(_) => continue,
            };
            for ((index, evidence), result) in indices.into_iter().zip(reading.lines) {
                if evidence == Some(RotationEvidence::ConflictingUpright) {
                    if let Some((_, original)) = lines[index].as_mut()
                        && let Some(reread) = result
                        && conflicting_rotation_reread(family, original, &reread)
                    {
                        mark_rotation_disputed(original, &mut disputed_bytes[index]);
                    }
                    continue;
                }
                if let Some(line) = result
                    && (preferred || is_recovered_script_line(family, &line))
                    && convincing_rotation(
                        printed_line(&lines[index]),
                        &line,
                        evidence == Some(RotationEvidence::Confirmed),
                    )
                    && replacements[index]
                        .as_ref()
                        .is_none_or(|(_, current)| line.confidence_milli > current.confidence_milli)
                {
                    replacements[index] = Some((family, line));
                }
            }
        }
        for ((index, evidence), crop) in rotated {
            if apply_rotated_line(
                &mut lines[index],
                replacements[index].take(),
                evidence == Some(RotationEvidence::Confirmed),
                &mut disputed_bytes[index],
            ) {
                crops[index] = crop;
            }
        }
        Ok(())
    }
}

fn printed_line(reading: &Option<(ModelFamily, OcrLine)>) -> Option<&OcrLine> {
    reading
        .as_ref()
        .map(|(_, line)| line)
        .filter(|line| !line.text.trim().is_empty())
}

fn needs_rotation_retry(line: Option<&OcrLine>) -> bool {
    line.is_none_or(|line| {
        // An upside-down word can decode as a weak run of digits.
        line.confidence_milli < ROTATION_NONLETTER_RETRY_CONFIDENCE_MILLI
            || (line.confidence_milli < ROTATION_RETRY_CONFIDENCE_MILLI
                && line.text.chars().any(char::is_alphabetic))
    })
}

fn convincing_rotation(original: Option<&OcrLine>, candidate: &OcrLine, confirmed: bool) -> bool {
    let text = candidate.text.trim();
    if text.is_empty() || candidate.confidence_milli < ROTATION_ACCEPT_CONFIDENCE_MILLI {
        return false;
    }
    if let Some(line) = original
        && text == line.text.trim()
    {
        // A confirmed change of axes can leave the text itself unchanged.
        return confirmed;
    }
    let letter_count = |line: &OcrLine| line.text.chars().filter(|c| c.is_alphabetic()).count();
    let letters = letter_count(candidate);
    letters >= 2
        && original.is_none_or(|line| {
            confirmed
                || (letters >= letter_count(line)
                    && candidate
                        .confidence_milli
                        .saturating_sub(line.confidence_milli)
                        >= ROTATION_CONFIDENCE_GAIN_MILLI)
        })
}

fn conflicting_rotation_label(family: ModelFamily, line: &OcrLine) -> Option<&str> {
    let text = line.text.trim();
    let letters = text.chars();
    // Try the same recognizer on a short label only. Avoid extra expensive
    // passes on paragraphs, mixed codes, or an already low-quality reading.
    if line.confidence_milli < ROTATION_ACCEPT_CONFIDENCE_MILLI
        || !(4..=16).contains(&letters.clone().count())
        || !letters.clone().all(char::is_alphabetic)
    {
        return None;
    }
    let in_script = if is_latin_family(family) || family == ModelFamily::EasternSlavic {
        uses_family_script(family, text)
    } else {
        is_recovered_script_line(family, line)
    };
    in_script.then_some(text)
}

fn conflicting_rotation_reread(family: ModelFamily, original: &OcrLine, reread: &OcrLine) -> bool {
    let (Some(before), Some(after)) = (
        conflicting_rotation_label(family, original),
        conflicting_rotation_label(family, reread),
    ) else {
        return false;
    };
    before.chars().count().abs_diff(after.chars().count()) <= 1
        && !before
            .chars()
            .flat_map(char::to_lowercase)
            .eq(after.chars().flat_map(char::to_lowercase))
}

fn mark_rotation_disputed(line: &mut OcrLine, disputed_byte: &mut Option<usize>) {
    line.ocr_readings_disagree = true;
    // Keep the warning on the body when the later pass extracts a verified link.
    *disputed_byte = Some(0);
}

fn apply_rotated_line(
    selected: &mut Option<(ModelFamily, OcrLine)>,
    replacement: Option<(ModelFamily, OcrLine)>,
    confirmed: bool,
    disputed_byte: &mut Option<usize>,
) -> bool {
    if let Some((family, mut line)) = replacement {
        if let Some(quad) = line.quad.as_mut() {
            quad.points.rotate_left(2);
        }
        *selected = Some((family, line));
        *disputed_byte = None;
        return true;
    }
    if confirmed && let Some((_, line)) = selected {
        mark_rotation_disputed(line, disputed_byte);
    }
    false
}

fn is_tall(bounds: &BoundingBox) -> bool {
    let xs = bounds.points.iter().map(|point| point.x);
    let ys = bounds.points.iter().map(|point| point.y);
    let width = xs.clone().fold(f32::NEG_INFINITY, f32::max) - xs.fold(f32::INFINITY, f32::min);
    let height = ys.clone().fold(f32::NEG_INFINITY, f32::max) - ys.fold(f32::INFINITY, f32::min);
    height >= width * 1.5
}

/// For each line the reading with the highest confidence among the families,
/// and the family that won most lines.
fn best_reading_per_line(
    readings: &[(ModelFamily, FamilyRecognition)],
    line_count: usize,
) -> (Vec<Option<(ModelFamily, OcrLine)>>, Option<ModelFamily>) {
    let mut best: Vec<Option<(ModelFamily, OcrLine)>> = vec![None; line_count];
    let order = readings
        .iter()
        .map(|(family, _)| *family)
        .collect::<Vec<_>>();
    for (family, recognition) in readings {
        for (slot, line) in best.iter_mut().zip(&recognition.lines) {
            let Some(line) = line else {
                continue;
            };
            if slot
                .as_ref()
                .is_none_or(|(_, current)| line.confidence_milli > current.confidence_milli)
            {
                *slot = Some((*family, line.clone()));
            }
        }
    }
    let winner = most_read_family(&best, &order);
    (best, winner)
}

fn most_read_family(
    lines: &[Option<(ModelFamily, OcrLine)>],
    order: &[ModelFamily],
) -> Option<ModelFamily> {
    order
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(position, family)| {
            let wins = lines
                .iter()
                .flatten()
                .filter(|(winner, line)| *winner == family && !line.text.trim().is_empty())
                .count();
            // On a tie the earlier, more preferred family wins.
            (wins > 0).then_some((family, wins, std::cmp::Reverse(position)))
        })
        .max_by_key(|(_, wins, position)| (*wins, *position))
        .map(|(family, _, _)| family)
}

fn preferred_language_hint(
    languages: &[String],
    order: &[ModelFamily],
    lines: &[Option<(ModelFamily, OcrLine)>],
) -> Option<String> {
    let family = most_read_family(lines, order).or_else(|| {
        // Text supplied by an unpreferred fallback has no preferred language.
        // For a blank result, only the first preferred family can supply a hint.
        order
            .first()
            .copied()
            .filter(|_| lines.iter().all(|line| printed_line(line).is_none()))
    })?;
    let mut matching = languages
        .iter()
        .filter(|language| ModelFamily::for_language(language) == Some(family));
    let first = matching.next()?;
    let base = language_base(first);
    // Recognition selects a family. Only keep a language hint when every
    // preference for that family agrees on the base language.
    matching
        .all(|language| language_base(language).eq_ignore_ascii_case(base))
        .then(|| first.clone())
}

struct WordDispute {
    line_index: usize,
    range: Range<usize>,
    word: String,
    families: [ModelFamily; 2],
    image: Arc<image::RgbImage>,
}

struct WordRereads {
    disputes: Vec<WordDispute>,
    // An inline link can later be recognized on its own. Keep the location
    // until that split so a verified link cannot leave a warning on the body.
    first_disputed_byte: Vec<Option<usize>>,
}

fn prepare_word_rereads(
    crops: &[CroppedLine],
    candidates: &[(ModelFamily, FamilyRecognition)],
    selected: &mut [Option<(ModelFamily, OcrLine)>],
    cancellation: &CancellationToken,
) -> Result<WordRereads, OcrError> {
    let mut disputes = Vec::new();
    let mut first_disputed_byte = vec![None; selected.len()];
    for (index, (crop, winner)) in crops.iter().zip(selected).enumerate() {
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        let Some((family, line)) = winner else {
            continue;
        };
        let mut rivals = candidates.iter().filter_map(|(rival_family, recognition)| {
            let rival = recognition.lines.get(index)?.as_ref()?;
            let token = disputed_word(*family, line, *rival_family, rival)?;
            Some((*rival_family, token))
        });
        let Some((other_family, (range, word, count, position))) = rivals.next() else {
            continue;
        };
        let mut earliest = range.start;
        let mut conflicting_proposals = false;
        for (_, (other_range, other_word, _, _)) in rivals {
            earliest = earliest.min(other_range.start);
            conflicting_proposals |= other_range != range || other_word != word;
        }
        line.ocr_readings_disagree = true;
        first_disputed_byte[index] = Some(earliest);
        if conflicting_proposals || disputes.len() >= WORD_REREAD_LIMIT || is_tall(&crop.bounds) {
            continue;
        }
        let Some(x) = mixed_word_geometry::word_x_range(&crop.image, count, position) else {
            continue;
        };
        let pixels = image::imageops::crop_imm(
            crop.image.as_ref(),
            x.start,
            0,
            x.end - x.start,
            crop.image.height(),
        );
        disputes.push(WordDispute {
            line_index: index,
            range,
            word: word.to_owned(),
            families: [*family, other_family],
            image: Arc::new(pixels.to_image()),
        });
    }
    Ok(WordRereads {
        disputes,
        first_disputed_byte,
    })
}

fn resolve_word_reread(
    row: &mut OcrLine,
    range: Range<usize>,
    proposed: &str,
    original: &(String, u16),
    alternative: &(String, u16),
) {
    let selected = &row.text[range.clone()];
    let both_confirm = |word: &str| {
        original.0.trim() == word
            && alternative.0.trim() == word
            && original.1.min(alternative.1) >= CONFIRMED_WORD_MIN_CONFIDENCE
    };
    if both_confirm(selected) || confirmed_word(selected, alternative, original) {
        row.ocr_readings_disagree = false;
    } else if both_confirm(proposed) || confirmed_word(proposed, original, alternative) {
        row.text.replace_range(range, proposed);
        // Keep the pre-existing measured confidence policy for a corrected word.
        row.confidence_milli = row.confidence_milli.min(alternative.1);
        row.ocr_readings_disagree = false;
    }
}

fn is_latin_family(family: ModelFamily) -> bool {
    matches!(family, ModelFamily::English | ModelFamily::Latin)
}

fn is_recovered_latin_line(line: &OcrLine) -> bool {
    if line.confidence_milli < 950 || line.ocr_readings_disagree {
        return false;
    }
    let mut letters = 0;
    let mut extended_latin = false;
    for letter in line.text.chars().filter(|letter| letter.is_alphabetic()) {
        letters += 1;
        if letter.is_ascii_alphabetic() {
            continue;
        }
        if !matches!(letter as u32, 0x00c0..=0x024f | 0x1e00..=0x1eff) {
            return false;
        }
        extended_latin = true;
    }
    letters >= 2 && extended_latin
}

fn is_recovered_script_line(family: ModelFamily, line: &OcrLine) -> bool {
    if line.confidence_milli < SCRIPT_RECOVERY_MIN_CONFIDENCE {
        return false;
    }
    let (mut specific, mut other) = (0, 0);
    for letter in line
        .text
        .chars()
        .filter(|character| character.is_alphabetic())
    {
        let code = letter as u32;
        let in_script = match family {
            ModelFamily::EasternSlavic => matches!(code, 0x0400..=0x052f),
            ModelFamily::ChineseGeneral => matches!(
                code, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af
            ),
            ModelFamily::Korean => matches!(
                code, 0x1100..=0x11ff | 0x3130..=0x318f | 0xa960..=0xa97f | 0xac00..=0xd7ff
            ),
            ModelFamily::Devanagari => matches!(code, 0x0900..=0x097f),
            ModelFamily::Arabic => matches!(
                code, 0x0600..=0x06ff | 0x0750..=0x077f | 0x08a0..=0x08ff | 0xfb50..=0xfdff | 0xfe70..=0xfeff
            ),
            ModelFamily::English | ModelFamily::Latin => false,
        };
        if in_script {
            specific += 1;
        } else {
            other += 1;
        }
    }
    specific >= 2 && specific > other
}

fn uses_family_script(family: ModelFamily, word: &str) -> bool {
    if family == ModelFamily::EasternSlavic {
        word.chars()
            .all(|c| c.is_alphabetic() && ('\u{0400}'..='\u{052f}').contains(&c))
    } else {
        word.chars()
            .all(|c| c.is_alphabetic() && (c.is_ascii() || ('\u{00c0}'..='\u{024f}').contains(&c)))
    }
}

fn auto_cyrillic_word(current: &OcrLine, rival: &OcrLine) -> bool {
    let length = current.text.chars().count();
    let rival_length = rival.text.chars().count();
    if current.confidence_milli > 900
        || rival.confidence_milli < 985
        || rival
            .confidence_milli
            .saturating_sub(current.confidence_milli)
            < 90
        || current.ocr_readings_disagree
        || rival.ocr_readings_disagree
        || current.quad.is_none()
        || current.quad != rival.quad
        || current.bounds != rival.bounds
        || !(5..=24).contains(&length)
        || !(5..=24).contains(&rival_length)
        || length.abs_diff(rival_length) > 2
        || !uses_family_script(ModelFamily::Latin, &current.text)
        || !uses_family_script(ModelFamily::EasternSlavic, &rival.text)
    {
        return false;
    }
    let mut distinctive = rival
        .text
        .chars()
        .filter(|&letter| !crate::homoglyphs::is_lookalike(letter))
        .flat_map(char::to_lowercase);
    distinctive
        .next()
        .is_some_and(|first| distinctive.any(|letter| letter != first))
}

fn recover_auto_cyrillic_words(
    page: &mut [Option<(ModelFamily, OcrLine)>],
    readings: &[(ModelFamily, FamilyRecognition)],
) {
    // A region with no established Latin reading does not provide mixed-script context.
    if !page.iter().flatten().any(|(_, row)| {
        row.confidence_milli >= 950
            && row.text.split_whitespace().any(|word| {
                word.chars().count() >= 4 && uses_family_script(ModelFamily::Latin, word)
            })
    }) {
        return;
    }
    let Some((_, slavic)) = readings
        .iter()
        .find(|(family, _)| *family == ModelFamily::EasternSlavic)
    else {
        return;
    };
    for (index, (slot, alternate)) in page.iter_mut().zip(&slavic.lines).enumerate() {
        let (Some((family, current)), Some(alternate)) = (slot, alternate) else {
            continue;
        };
        if !auto_cyrillic_word(current, alternate) {
            continue;
        }
        let latin_support = readings.iter().any(|(other, reading)| {
            *other != *family
                && is_latin_family(*other)
                && reading
                    .lines
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_some_and(|row| {
                        row.bounds == current.bounds
                            && row.quad == current.quad
                            && ((row.text == current.text && row.confidence_milli >= 950)
                                || (uses_family_script(ModelFamily::Latin, &row.text)
                                    && row.confidence_milli
                                        >= alternate.confidence_milli.saturating_sub(15)))
                    })
        });
        if !latin_support {
            *family = ModelFamily::EasternSlavic;
            current.text.clone_from(&alternate.text);
            current.confidence_milli = alternate.confidence_milli;
        }
    }
}

fn words_with_spans(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let mut remainder = text;
    std::iter::from_fn(move || {
        let trimmed = remainder.trim_start();
        let word = trimmed.split_whitespace().next()?;
        let start = text.len() - trimmed.len();
        remainder = &trimmed[word.len()..];
        Some((start..start + word.len(), word))
    })
}

/// Only nominate a single alphabetic token. Matching context is evidence
/// that the recognizers read the same line and the surrounding text agrees.
fn disputed_word<'a>(
    selected_family: ModelFamily,
    selected: &OcrLine,
    alternative_family: ModelFamily,
    alternative: &'a OcrLine,
) -> Option<(Range<usize>, &'a str, usize, usize)> {
    let cross_script = (is_latin_family(selected_family)
        && alternative_family == ModelFamily::EasternSlavic)
        || (selected_family == ModelFamily::EasternSlavic && is_latin_family(alternative_family));
    if !cross_script
        || selected.text == alternative.text
        || selected.confidence_milli.min(alternative.confidence_milli)
            < DISPUTED_LINE_MIN_CONFIDENCE
        || selected
            .confidence_milli
            .abs_diff(alternative.confidence_milli)
            > DISPUTED_LINE_MAX_DIFFERENCE
    {
        return None;
    }
    let original = words_with_spans(&selected.text).collect::<Vec<_>>();
    let other = alternative.text.split_whitespace().collect::<Vec<_>>();
    if original.len() != other.len() {
        return None;
    }
    let mut anchors = 0;
    let mut dispute = None;
    for (index, ((range, left), &right)) in original.iter().zip(&other).enumerate() {
        if *left == right {
            anchors += usize::from(right.chars().any(char::is_alphanumeric));
            continue;
        }
        let (left_count, right_count) = (left.chars().count(), right.chars().count());
        if dispute.is_some()
            || !(3..=24).contains(&left_count)
            || !(3..=24).contains(&right_count)
            || left_count.abs_diff(right_count) > 2
            || !uses_family_script(selected_family, left)
            || !uses_family_script(alternative_family, right)
        {
            return None;
        }
        dispute = Some((range.clone(), right, original.len(), index));
    }
    (anchors >= 2).then_some(dispute).flatten()
}

fn confirmed_word(expected: &str, original: &(String, u16), alternative: &(String, u16)) -> bool {
    !original.0.trim().is_empty()
        && alternative.0.trim() == expected
        && alternative.1 >= CONFIRMED_WORD_MIN_CONFIDENCE
        && alternative.1.saturating_sub(original.1) >= CONFIRMED_WORD_MARGIN
}

fn quoted_file_span(text: &str) -> Option<Range<usize>> {
    let mut quotes = text.match_indices('"').map(|(index, _)| index);
    while let (Some(open), Some(close)) = (quotes.next(), quotes.next()) {
        let name = &text[open + 1..close];
        let Some((stem, extension)) = name.rsplit_once('.') else {
            continue;
        };
        if name.len() <= 96
            && !stem.contains(['/', '\\', ':'])
            && matches!(
                extension.to_ascii_lowercase().as_str(),
                "exe" | "dll" | "cmd" | "bat"
            )
            && stem.split_whitespace().any(|word| {
                word.len() >= 3
                    && word.contains('i')
                    && word.bytes().filter(u8::is_ascii_uppercase).count() >= 2
                    && word
                        .bytes()
                        .all(|ch| ch.is_ascii_uppercase() || matches!(ch, b'i' | b'l'))
            })
        {
            return Some(open..close + 1);
        }
    }
    None
}

fn confirmed_filename_reading<'a>(
    original: &str,
    reading: &'a [(String, f32)],
) -> Option<(&'a str, u16)> {
    let [(text, score)] = reading else {
        return None;
    };
    let text = text.trim();
    let name = text
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(text);
    let confidence = confidence_milli(Some(*score));
    (confidence >= 950
        && original.len() == name.len()
        && original != name
        && original
            .bytes()
            .zip(name.bytes())
            .all(|(a, b)| a == b || (matches!(a, b'I' | b'i' | b'l') && b == b'I')))
    .then_some((name, confidence))
}

fn detector_config(side_limit: u32) -> TextDetectionConfig {
    TextDetectionConfig {
        unclip_ratio: 2.0,
        limit_side_len: Some(side_limit),
        limit_type: Some(LimitType::Max),
        max_side_len: Some(4000),
        ..TextDetectionConfig::default()
    }
}

fn better_family(
    best: Option<(ModelFamily, FamilyRecognition)>,
    candidate: (ModelFamily, FamilyRecognition),
) -> Option<(ModelFamily, FamilyRecognition)> {
    if best
        .as_ref()
        .is_none_or(|(_, best)| candidate.1.average_confidence > best.average_confidence)
    {
        Some(candidate)
    } else {
        best
    }
}

impl InferenceAdapter for PpOcrAdapter {
    fn recognize(
        &self,
        image: &RgbaImage,
        language_policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError> {
        let started = std::time::Instant::now();
        let (width, height) = image.dimensions();
        let window = content_window::select(image, cancellation)?;
        let cropped = window.map(|rect| {
            image::imageops::crop_imm(image, rect.x as u32, rect.y as u32, rect.width, rect.height)
                .to_image()
        });
        let image = cropped.as_ref().unwrap_or(image);
        let prepared = std::time::Instant::now();
        let rgb = Arc::new(image::buffer::ConvertBuffer::convert(image));
        let converted = std::time::Instant::now();
        let mut document = self.recognize_once(image, &rgb, language_policy, cancellation)?;
        let recognized = std::time::Instant::now();
        self.recover_missing_detections(image, &rgb, language_policy, &mut document, cancellation)?;
        let recovered = std::time::Instant::now();
        self.reread_quantity_prefixes(image, language_policy, &mut document.lines, cancellation)?;
        self.reread_decimal_prefixes(&rgb, &mut document.lines, cancellation)?;
        self.reread_emphatic_case(&rgb, language_policy, &mut document.lines, cancellation)?;
        self.reread_hyphenated_case(&rgb, language_policy, &mut document.lines, cancellation)?;
        self.reread_caption_after_icon(&rgb, &mut document.lines, cancellation)?;
        let refined = std::time::Instant::now();
        self.recover_native_tiles(image, &rgb, language_policy, &mut document, cancellation)?;
        if let Some(window) = window {
            content_window::restore_positions(&mut document.lines, window);
        }
        eprintln!(
            "ocr_stages width={width} height={height} rgba_to_rgb_ms={} initial_ms={} recovery_ms={} refinement_ms={} tile_recovery_ms={} content_width={} content_height={} crop_ms={}",
            (converted - prepared).as_millis(),
            (recognized - converted).as_millis(),
            (recovered - recognized).as_millis(),
            (refined - recovered).as_millis(),
            refined.elapsed().as_millis(),
            image.width(),
            image.height(),
            (prepared - started).as_millis(),
        );
        Ok(document)
    }
}

impl PpOcrAdapter {
    fn recognize_once(
        &self,
        image: &RgbaImage,
        rgb: &Arc<image::RgbImage>,
        language_policy: &OcrLanguagePolicy,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError> {
        let crops = self.detect_shared_lines(Arc::clone(rgb), cancellation)?;
        self.recognize_crops(image, rgb, language_policy, crops, cancellation)
    }

    fn recognize_crops(
        &self,
        image: &RgbaImage,
        rgb: &image::RgbImage,
        language_policy: &OcrLanguagePolicy,
        mut crops: Vec<CroppedLine>,
        cancellation: &CancellationToken,
    ) -> Result<OcrDocument, OcrError> {
        let image_size = (image.width(), image.height());
        let (language, lines, first_disputed_byte) = match language_policy {
            OcrLanguagePolicy::Prefer(languages) => {
                // The user's languages: each line takes the family that reads
                // it best.
                let families = preferred_model_families(languages);
                if families.is_empty() {
                    return Err(OcrError::LanguageUnavailable);
                }
                let mut readings = Vec::with_capacity(families.len());
                for (_, family) in &families {
                    readings.push((
                        *family,
                        self.recognize_family(
                            *family,
                            &crops,
                            image.width(),
                            image.height(),
                            cancellation,
                        )?,
                    ));
                }
                let primary: Vec<_> = families.iter().map(|(_, family)| *family).collect();
                let (mut lines, _) = best_reading_per_line(&readings, crops.len());
                self.restore_extended_latin(
                    &crops,
                    &readings,
                    &mut lines,
                    image_size,
                    cancellation,
                )?;
                let mut first_disputed_byte =
                    self.reread_disputed_words(&crops, &readings, &mut lines, cancellation)?;
                self.recover_missing_script_lines(
                    &crops,
                    &families,
                    &mut lines,
                    image_size,
                    cancellation,
                )?;
                self.retry_rotated_lines(
                    &mut crops,
                    &primary,
                    &mut lines,
                    &mut first_disputed_byte,
                    image_size,
                    cancellation,
                )?;
                self.refine_small_lines(
                    rgb,
                    &mut crops,
                    small_line::Languages::Preferred(&primary),
                    &mut lines,
                    cancellation,
                )?;
                let language = preferred_language_hint(languages, &primary, &lines);
                (language, lines, first_disputed_byte)
            }
            OcrLanguagePolicy::Auto => {
                // Without a hint every family competes; mixing them line by
                // line would let an unrelated model win a line with a
                // confident misreading, so one family reads the region.
                let mut best: Option<(ModelFamily, FamilyRecognition)> = None;
                let mut mixed_script_candidates = Vec::new();
                for family in ModelFamily::ALL {
                    let candidate = self.recognize_family(
                        family,
                        &crops,
                        image.width(),
                        image.height(),
                        cancellation,
                    )?;
                    if is_latin_family(family) || family == ModelFamily::EasternSlavic {
                        mixed_script_candidates.push((family, candidate.clone()));
                    }
                    best = better_family(best, (family, candidate));
                }
                let (family, result) = best.ok_or(OcrError::Engine)?;
                let mut lines = result
                    .lines
                    .into_iter()
                    .map(|line| line.map(|line| (family, line)))
                    .collect::<Vec<_>>();
                recover_auto_cyrillic_words(&mut lines, &mixed_script_candidates);
                self.reread_words_with_neighbour_ink(
                    rgb,
                    &mut lines,
                    &mixed_script_candidates,
                    cancellation,
                )?;
                self.reread_operator_gaps(
                    rgb,
                    &crops,
                    &mut lines,
                    &mixed_script_candidates,
                    cancellation,
                )?;
                self.reread_isolated_rows(
                    &crops,
                    &mut lines,
                    &mixed_script_candidates,
                    cancellation,
                )?;
                let mut first_disputed_byte = self.reread_disputed_words(
                    &crops,
                    &mixed_script_candidates,
                    &mut lines,
                    cancellation,
                )?;
                self.retry_rotated_lines(
                    &mut crops,
                    &[family],
                    &mut lines,
                    &mut first_disputed_byte,
                    image_size,
                    cancellation,
                )?;
                self.refine_small_lines(
                    rgb,
                    &mut crops,
                    small_line::Languages::Auto(family),
                    &mut lines,
                    cancellation,
                )?;
                (None, lines, first_disputed_byte)
            }
        };
        let mut result = Vec::with_capacity(crops.len());
        for ((crop, reading), first_disputed_byte) in
            crops.iter().zip(lines).zip(first_disputed_byte)
        {
            let Some((family, line)) = reading else {
                continue;
            };
            let (mut body, label) = match self.separate_inline_read_more(
                crop,
                family,
                &line,
                first_disputed_byte,
                cancellation,
            ) {
                Ok(Some([body, label])) => (body, Some(label)),
                Err(OcrError::Cancelled) => return Err(OcrError::Cancelled),
                Ok(None) | Err(_) => (line, None),
            };
            if let Err(OcrError::Cancelled) =
                self.reread_quoted_name(crop, family, &mut body, cancellation)
            {
                return Err(OcrError::Cancelled);
            }
            if let Err(OcrError::Cancelled) =
                self.recover_leading_slash(crop, family, &mut body, cancellation)
            {
                return Err(OcrError::Cancelled);
            }
            if let Err(OcrError::Cancelled) =
                self.reread_reaction_count(image, rgb, family, &mut body, cancellation)
            {
                return Err(OcrError::Cancelled);
            }
            result.push(body);
            result.extend(label);
        }
        if cancellation.is_cancelled() {
            return Err(OcrError::Cancelled);
        }
        reaction_count::suppress_separated_icons(image, &mut result);
        Ok(OcrDocument {
            lines: result,
            language,
        })
    }
}

/// An isolated stroke in front of the first word only nominates a reread.
/// Measure its slope in the rectified line and stop the crop in a word gap.
fn leading_slash_crop(image: &image::RgbImage) -> Option<(char, u32)> {
    let (width, height) = image.dimensions();
    if !(8..=128).contains(&height) || width < height * 2 {
        return None;
    }
    let paper = *image.get_pixel(0, 0);
    let contrast = |pixel: &image::Rgb<u8>| {
        (0..3)
            .map(|i| paper[i].abs_diff(pixel[i]))
            .max()
            .unwrap_or(0)
    };
    if contrast(image.get_pixel(0, height - 1)) > 32 {
        return None;
    }
    let ink = |x, y| contrast(image.get_pixel(x, y)) >= 72;
    let occupied = |x| (0..height).any(|y| ink(x, y));
    let left = (0..=height / 2).find(|&x| occupied(x))?;
    let right = (left..(left + height).min(width)).find(|&x| !occupied(x))?;
    if right - left < 3 || right - left > height * 3 / 4 {
        return None;
    }
    let mut stroke = Vec::new();
    for y in 0..height {
        let mut pixels = (left..right).filter(|&x| ink(x, y));
        if let Some(first) = pixels.next() {
            let last = pixels.next_back().unwrap_or(first);
            if last - first + 1 > (height / 6).max(2) {
                return None;
            }
            stroke.push((y as i32, (first + last) as i32));
        }
    }
    let &(top, x_top) = stroke.first()?;
    let &(bottom, x_bottom) = stroke.last()?;
    let rise = bottom - top;
    let run = x_bottom - x_top; // centers are in half-pixels
    if stroke.len() < (height / 2) as usize
        || stroke.len() != (rise + 1) as usize
        || run.abs() < 4
        || run.abs() > 2 * rise
        || stroke
            .iter()
            .any(|&(y, x)| ((x - x_top) * rise - run * (y - top)).abs() > 2 * rise)
    {
        return None;
    }
    let word_start = (right..(right + height / 2 + 1).min(width)).find(|&x| occupied(x))?;
    let limit = width.min(word_start + 16 * height);
    let mut gap = 0;
    for x in word_start..limit {
        if occupied(x) {
            gap = 0;
        } else {
            gap += 1;
            if gap >= (height / 6).max(3) {
                return Some((if run > 0 { '\\' } else { '/' }, x + 1));
            }
        }
    }
    None
}

fn confirmed_slash_prefix(source: &str, slash: char, short_read: &str) -> bool {
    let Some(first) = source.split_whitespace().next() else {
        return false;
    };
    if !first.starts_with(char::is_alphabetic) {
        return false;
    }
    let Some(read) = short_read.trim().strip_prefix(slash) else {
        return false;
    };
    let word = first.trim_end_matches([',', '.', ';', ':', '!', '?']);
    read == first || read == word
}

/// Browser reviews can render the expansion link in a different ink color
/// inside the detector's last line. A color boundary only nominates a crop;
/// its independent reading must also confirm the actual control text.
fn inline_blue_tail_split(image: &image::RgbImage) -> Option<u32> {
    let (width, height) = image.dimensions();
    if height < 8 || width < height.saturating_mul(4) {
        return None;
    }
    let mut label_start = width;
    let mut label_end = 0;
    let mut blue_columns = 0;
    for x in (width / 2..width).rev() {
        let mut dark = false;
        let mut blue = 0;
        for y in 0..height {
            let [r, g, b] = image.get_pixel(x, y).0;
            let lightest = r.max(g).max(b);
            dark |= lightest <= 175 && lightest - r.min(g).min(b) <= 52;
            blue += u32::from(b >= 210 && b.saturating_sub(r.max(g)) >= 32);
        }
        if dark {
            if blue_columns == 0 {
                return None;
            }
            let gap = label_start - x;
            let label_width = label_end - label_start + 1;
            return ((3..=height).contains(&gap)
                && (height * 2..=height.saturating_mul(6)).contains(&label_width)
                && label_width <= blue_columns * 3
                && width - label_end <= height)
                .then_some(x + gap / 2);
        }
        if blue >= 2 {
            label_start = x;
            label_end = label_end.max(x);
            blue_columns += 1;
        }
    }
    None
}

fn confirmed_review_body<'a>(full: &'a str, body: &str) -> Option<&'a str> {
    let tail = full.strip_prefix(body)?;
    if body.split_whitespace().take(3).count() != 3 {
        return None;
    }
    let (extra, label_suffix) = if tail.starts_with(char::is_whitespace) {
        (0, tail)
    } else {
        // A clipped word can read as one letter in the isolated crop and two
        // in the mixed line. Keep the whole original token instead of dropping
        // a possible body character when the link has been verified separately.
        let clipped_word = body.split_whitespace().next_back()?;
        if clipped_word.len() != 1
            || !clipped_word.as_bytes()[0].is_ascii_alphabetic()
            || !tail.starts_with(|character: char| character.is_ascii_alphabetic())
            || !tail[1..].starts_with(char::is_whitespace)
        {
            return None;
        }
        (1, &tail[1..])
    };
    ((1..=3).contains(&label_suffix.split_whitespace().count())
        && label_suffix.trim().chars().count() <= 20)
        .then_some(&full[..body.len() + extra])
}

fn split_reading_quad(quad: PhysicalQuad, split: u32, width: u32) -> Option<[PhysicalQuad; 2]> {
    let [tl, tr, br, bl] = quad.points;
    let horizontal = |left: PhysicalPoint, right: PhysicalPoint| {
        right.x > left.x && right.x.abs_diff(left.x) >= right.y.abs_diff(left.y).saturating_mul(3)
    };
    if !horizontal(tl, tr) || !horizontal(bl, br) {
        return None;
    }
    let progress = f64::from(split) / f64::from(width);
    let lerp = |left: PhysicalPoint, right: PhysicalPoint| {
        let axis = |a: i32, b: i32| {
            (f64::from(a) + (f64::from(b) - f64::from(a)) * progress).round() as i32
        };
        PhysicalPoint {
            x: axis(left.x, right.x),
            y: axis(left.y, right.y),
        }
    };
    let top = lerp(tl, tr);
    let bottom = lerp(bl, br);
    let body = PhysicalQuad {
        points: [tl, top, bottom, bl],
    };
    let label = PhysicalQuad {
        points: [top, tr, br, bottom],
    };
    (body.is_valid() && label.is_valid()).then_some([body, label])
}

fn language_base(language: &str) -> &str {
    language.split(['-', '_']).next().unwrap_or(language)
}

fn preferred_model_families(languages: &[String]) -> Vec<(String, ModelFamily)> {
    let mut families = Vec::with_capacity(languages.len());
    for language in languages {
        let Some(family) = ModelFamily::for_language(language) else {
            continue;
        };
        if families
            .iter()
            .any(|(_, existing_family)| *existing_family == family)
        {
            continue;
        }
        families.push((language.clone(), family));
    }
    families
}

fn quad_for(bounds: &BoundingBox, image_width: u32, image_height: u32) -> Option<PhysicalQuad> {
    let mut sorted: [_; 4] = bounds.points.as_slice().try_into().ok()?;
    if sorted
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return None;
    }
    // Match oar-ocr 0.9.2 get_rotate_crop_image: it canonicalizes detector
    // point order and turns tall rectified crops 90 degrees counterclockwise.
    // The returned quad must describe the recognition image's reading axes.
    sorted.sort_by(|a, b| a.x.total_cmp(&b.x));
    let (tl, bl) = if sorted[1].y < sorted[0].y {
        (1, 0)
    } else {
        (0, 1)
    };
    let (tr, br) = if sorted[3].y < sorted[2].y {
        (3, 2)
    } else {
        (2, 3)
    };
    let mut points = [sorted[tl], sorted[tr], sorted[br], sorted[bl]];
    let distance =
        |a: usize, b: usize| (points[a].x - points[b].x).hypot(points[a].y - points[b].y);
    let width = distance(0, 1).max(distance(2, 3)).round();
    let height = distance(0, 3).max(distance(1, 2)).round();
    if height >= width * 1.5 {
        points.rotate_left(1);
    }
    let quad = PhysicalQuad {
        points: points.map(|point| PhysicalPoint {
            x: point.x.round().clamp(0.0, image_width as f32) as i32,
            y: point.y.round().clamp(0.0, image_height as f32) as i32,
        }),
    };
    quad.is_within(bounds_for(bounds, image_width, image_height))
        .then_some(quad)
}

fn bounds_for(bounds: &BoundingBox, image_width: u32, image_height: u32) -> PhysicalRect {
    let points = &bounds.points;
    let min_x = points
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let min_y = points
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let max_x = points
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .clamp(0.0, image_width as f32) as u32;
    let max_y = points
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .clamp(0.0, image_height as f32) as u32;
    PhysicalRect {
        x: i32::try_from(min_x).unwrap_or(i32::MAX),
        y: i32::try_from(min_y).unwrap_or(i32::MAX),
        width: max_x.saturating_sub(min_x),
        height: max_y.saturating_sub(min_y),
    }
}

fn recognition_tensor_width((width, height): (u32, u32)) -> usize {
    // Match the recognizer's dynamic width, including its default floor and cap.
    let [_, input_height, input_width] = DEFAULT_REC_IMAGE_SHAPE;
    let ratio = (width as f32 / height.max(1) as f32).max(input_width as f32 / input_height as f32);
    ((input_height as f32 * ratio) as usize).min(DEFAULT_MAX_IMG_WIDTH)
}

fn split_recognition_batch<T>(batch: &mut [T], width: impl Fn(&T) -> usize) -> [&[T]; 2] {
    if batch.len() < 3 {
        return [batch, &[]];
    }
    let mut sorted = [0; MAX_LINES_PER_BATCH];
    let widths = &mut sorted[..batch.len()];
    for (width_slot, item) in widths.iter_mut().zip(batch.iter()) {
        *width_slot = width(item);
    }
    widths.sort_unstable();
    let widest = widths[widths.len() - 1];
    let original_cost = widths.len() * widest;
    let split = (1..widths.len())
        .map(|index| {
            (
                index,
                index * widths[index - 1] + (widths.len() - index) * widest,
            )
        })
        .min_by_key(|&(_, cost)| cost);
    // Pay for one extra inference call only if the two smaller tensors
    // together use at most half the elements of the original batch tensor.
    if let Some((index, _)) = split.filter(|&(_, cost)| cost <= original_cost / 2) {
        batch.sort_by_key(width);
        let (first, second) = batch.split_at(index);
        [first, second]
    } else {
        [batch, &[]]
    }
}

fn confidence_milli(confidence: Option<f32>) -> u16 {
    (confidence.unwrap_or_default().clamp(0.0, 1.0) * 1000.0).round() as u16
}

fn postprocess_text(family: ModelFamily, text: &str) -> String {
    if family != ModelFamily::Arabic {
        return text.to_owned();
    }
    let bidi = unicode_bidi::BidiInfo::new(text, None);
    bidi.paragraphs
        .first()
        .map(|paragraph| {
            bidi.reorder_line(paragraph, paragraph.range.clone())
                .into_owned()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{ModelFamily, postprocess_text, preferred_model_families};

    #[test]
    fn a_panic_while_reading_reloads_the_recognizers_for_the_next_request() {
        let recognizers = std::sync::Mutex::new(std::collections::HashMap::from([(
            super::ModelFamily::English,
            "broken session",
        )]));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reading = super::lock_recognizers(&recognizers);
            panic!("expected test panic");
        }));
        assert!(panicked.is_err());

        assert!(super::lock_recognizers(&recognizers).is_empty());
        super::lock_recognizers(&recognizers).insert(super::ModelFamily::English, "loaded again");
        assert_eq!(super::lock_recognizers(&recognizers).len(), 1);
    }

    #[test]
    fn recognition_batches_split_a_wide_outlier_and_keep_ordinary_inputs_in_order() {
        let short = super::recognition_tensor_width((64, 24));
        let wide = super::recognition_tensor_width((1600, 24));
        assert_eq!((short, wide), (320, 3200));
        assert_eq!(super::recognition_tensor_width((1200, 24)), 2400);

        let mut batch: [_; super::MAX_LINES_PER_BATCH] =
            std::array::from_fn(|index| (index, if index == 7 { wide } else { short }));
        let [narrow, wide] = super::split_recognition_batch(&mut batch, |&(_, width)| width);
        assert_eq!(wide, [(7, 3200)]);
        assert!(
            narrow
                .iter()
                .all(|&(index, width)| index != 7 && width == short)
        );
        assert_eq!(narrow.len(), 15);
        assert!(narrow.windows(2).all(|pair| pair[0].0 < pair[1].0));

        let mut ordinary = [(0, 640), (1, 320), (2, 480)];
        let original = ordinary;
        let [unchanged, empty] = super::split_recognition_batch(&mut ordinary, |&(_, width)| width);
        assert_eq!(unchanged, original);
        assert!(empty.is_empty());
    }

    #[test]
    fn weak_or_missing_lines_need_a_convincing_rotated_reading() {
        let weak = line(" B6", 720).unwrap();
        let stable = line("SayFlex keeps the source text.", 980).unwrap();
        let words = line("Перевод выделенной области", 998).unwrap();
        assert!(super::needs_rotation_retry(None));
        assert!(super::needs_rotation_retry(Some(&weak)));
        assert!(!super::needs_rotation_retry(Some(&stable)));
        assert!(!super::needs_rotation_retry(line("123", 780).as_ref()));
        assert!(super::needs_rotation_retry(line("9", 500).as_ref()));
        assert!(super::needs_rotation_retry(line("08000", 547).as_ref()));
        assert!(super::convincing_rotation(None, &words, false));
        assert!(super::convincing_rotation(Some(&weak), &words, false));
        assert!(!super::convincing_rotation(Some(&stable), &words, false));
        let wrong = line("MONS", 1000).unwrap();
        let corrected = line("SNOW", 990).unwrap();
        assert!(!super::convincing_rotation(Some(&wrong), &corrected, false));
        assert!(super::convincing_rotation(Some(&wrong), &corrected, true));
        assert!(super::convincing_rotation(
            Some(&corrected),
            &corrected,
            true
        ));
        assert!(!super::convincing_rotation(
            Some(&corrected),
            &corrected,
            false
        ));
        assert!(!super::convincing_rotation(
            Some(&wrong),
            &line("9", 990).unwrap(),
            true
        ));
        assert!(!super::convincing_rotation(
            Some(&weak),
            &line(" B6", 999).unwrap(),
            false,
        ));
        assert!(!super::convincing_rotation(
            None,
            &line("123", 999).unwrap(),
            false,
        ));
        assert!(!super::convincing_rotation(
            None,
            &line("new text", 850).unwrap(),
            false,
        ));
    }

    #[test]
    fn conflicting_rotation_needs_reliable_changed_text_in_the_same_script() {
        let original = line("MONS", 1000).unwrap();
        let reread = |text, confidence| {
            super::conflicting_rotation_reread(
                ModelFamily::English,
                &original,
                &line(text, confidence).unwrap(),
            )
        };
        assert!(reread("SNOW", 1000));
        assert!(!reread("SNOW", 899));
        assert!(!reread("mons", 1000));
        assert!(!reread("СНЕГ", 1000));
        assert!(!reread("SNO2", 1000));
        assert!(!reread("LONGERWORD", 1000));
        assert!(!reread("NO", 1000));

        let mut kept = original.clone();
        let mut disputed = None;
        super::mark_rotation_disputed(&mut kept, &mut disputed);
        assert!(kept.ocr_readings_disagree);
        assert_eq!(disputed, Some(0));
        assert_eq!(kept.text, original.text);
        assert_eq!(kept.quad, original.quad);
        assert_eq!(kept.confidence_milli, original.confidence_milli);
    }

    #[test]
    fn confirmed_rotation_warns_without_credible_reread_and_accepts_matching_text() {
        use rust_protocol::{PhysicalPoint, PhysicalQuad};

        let original = line("MONS", 1000).unwrap();
        let rotated = line("SNOW", 850).unwrap();
        for confirmed in [false, true] {
            let mut selected = Some((ModelFamily::English, original.clone()));
            let mut disputed_byte = None;
            let replacement = super::convincing_rotation(Some(&original), &rotated, confirmed)
                .then(|| (ModelFamily::English, rotated.clone()));
            assert!(!super::apply_rotated_line(
                &mut selected,
                replacement,
                confirmed,
                &mut disputed_byte,
            ));
            let retained = selected.unwrap().1;
            assert_eq!(retained.text, original.text);
            assert_eq!(retained.ocr_readings_disagree, confirmed);
            assert_eq!(disputed_byte, confirmed.then_some(0));
        }

        let quad = PhysicalQuad {
            points: [(0, 0), (20, 0), (20, 10), (0, 10)].map(|(x, y)| PhysicalPoint { x, y }),
        };
        for text in ["WOW", "22"] {
            let original = line(text, 1000).unwrap();
            let mut rotated = line(text, 990).unwrap();
            rotated.quad = Some(quad);
            assert!(super::convincing_rotation(Some(&original), &rotated, true));
            let mut selected = Some((ModelFamily::English, original));
            let mut disputed_byte = None;
            assert!(super::apply_rotated_line(
                &mut selected,
                Some((ModelFamily::English, rotated)),
                true,
                &mut disputed_byte,
            ));
            let updated = selected.unwrap().1;
            assert_eq!(updated.text, text);
            assert_eq!(updated.quad.unwrap().points[0], quad.points[2]);
            assert!(!updated.ocr_readings_disagree);
            assert_eq!(disputed_byte, None);
        }
    }

    #[test]
    fn missing_line_recovery_requires_confidence_and_letters_in_the_family_script() {
        for (family, text) in [
            (ModelFamily::Arabic, "الشاشة"),
            (ModelFamily::ChineseGeneral, "螢幕"),
            (ModelFamily::ChineseGeneral, "画面の翻訳"),
            (ModelFamily::Korean, "화면 번역"),
            (ModelFamily::Devanagari, "स्क्रीन"),
            (ModelFamily::EasternSlavic, "Экран 12"),
        ] {
            assert!(super::is_recovered_script_line(
                family,
                &line(text, 990).unwrap()
            ));
            assert!(!super::is_recovered_script_line(
                family,
                &line(text, 890).unwrap()
            ));
        }
        for text in ["  ", "١٢٣", "OK", "▲□", "ش", "AR128 اب"] {
            assert!(!super::is_recovered_script_line(
                ModelFamily::Arabic,
                &line(text, 999).unwrap()
            ));
        }
        assert!(!super::is_recovered_script_line(
            ModelFamily::Arabic,
            &line("翻译", 999).unwrap()
        ));
    }

    #[test]
    fn unread_latin_recovery_requires_an_agreed_reading_with_extended_letters() {
        for text in ["Příliš", "Łódź 12", "Türkçe", "Sí", "điện thoại"] {
            assert!(super::is_recovered_latin_line(&line(text, 950).unwrap()));
            assert!(!super::is_recovered_latin_line(&line(text, 949).unwrap()));
            let mut disputed = line(text, 999).unwrap();
            disputed.ocr_readings_disagree = true;
            assert!(!super::is_recovered_latin_line(&disputed));
        }
        for text in ["Open", "12%", "é", "Café экран", "Příliš 中国"] {
            assert!(!super::is_recovered_latin_line(&line(text, 999).unwrap()));
        }
    }

    #[test]
    fn isolated_leading_diagonal_selects_a_short_crop_in_the_observed_direction() {
        use image::{Rgb, RgbImage};

        for (slash, light_background) in [('\\', true), ('/', false)] {
            let (paper, ink) = if light_background {
                (Rgb([248, 249, 255]), Rgb([35, 38, 45]))
            } else {
                (Rgb([32, 35, 40]), Rgb([220, 227, 239]))
            };
            let mut image = RgbImage::from_pixel(85, 18, paper);
            for y in 3..15 {
                let offset = if slash == '\\' { y - 3 } else { 14 - y };
                image.put_pixel(2 + offset / 3, y, ink);
                for x in [8, 10, 12, 14, 25, 27] {
                    image.put_pixel(x, y, ink);
                }
            }
            let (observed, width) = super::leading_slash_crop(&image).unwrap();
            assert_eq!(observed, slash);
            assert!((15..=25).contains(&width));
        }
    }

    #[test]
    fn a_vertical_stem_or_blank_margin_cannot_nominate_a_path_separator() {
        use image::{Rgb, RgbImage};

        let mut image = RgbImage::from_pixel(85, 18, Rgb([255; 3]));
        assert!(super::leading_slash_crop(&image).is_none());
        for y in 3..15 {
            for x in [2, 9, 12, 15, 26] {
                image.put_pixel(x, y, Rgb([40; 3]));
            }
        }
        assert!(super::leading_slash_crop(&image).is_none());
    }

    #[test]
    fn a_short_read_must_confirm_the_same_slash_and_case_sensitive_first_token() {
        assert!(super::confirmed_slash_prefix(
            "Assets, open it",
            '\\',
            r"\Assets,"
        ));
        assert!(super::confirmed_slash_prefix(
            "Assets, open it",
            '/',
            "/Assets"
        ));
        for short in [
            "Assets,",
            "/Assets,",
            r"\assets,",
            r"\Asset",
            r"\\Assets",
            r"\Assets2",
        ] {
            assert!(
                !super::confirmed_slash_prefix("Assets, open it", '\\', short),
                "{short}"
            );
        }
        assert!(!super::confirmed_slash_prefix(r"\Assets", '\\', r"\Assets"));
    }

    #[test]
    fn inline_control_candidate_requires_dark_body_and_a_separate_blue_tail() {
        use image::{Rgb, RgbImage};

        let mut line = RgbImage::from_pixel(400, 20, Rgb([249, 249, 251]));
        for x in 2..315 {
            for y in 4..15 {
                let ink = if y == 5 && x % 4 == 0 {
                    [75, 152, 224]
                } else {
                    [61, 64, 70]
                };
                line.put_pixel(x, y, Rgb(ink));
            }
        }
        assert!(super::inline_blue_tail_split(&line).is_none());
        for x in 325..397 {
            if x % 3 != 0 {
                for y in 5..15 {
                    line.put_pixel(x, y, Rgb([84, 125, 255]));
                }
            }
        }
        assert_eq!(super::inline_blue_tail_split(&line), Some(319));
        line.put_pixel(397, 9, Rgb([62, 66, 72]));
        assert!(super::inline_blue_tail_split(&line).is_none());
    }

    #[test]
    fn reading_the_short_crop_must_keep_all_review_words_before_the_label() {
        let full = "Recarga. Recomiendo algo qi 4ntaTb euë";
        let body = "Recarga. Recomiendo algo qi";
        assert_eq!(super::confirmed_review_body(full, body), Some(body));
        assert_eq!(super::confirmed_review_body(full, "Recarga."), None);
        assert_eq!(
            super::confirmed_review_body(full, "Recarga. Recomiendo algo q"),
            Some(body)
        );
        assert_eq!(
            super::confirmed_review_body(
                "Recarga. Recomiendo algo que 4ntaTb euë",
                "Recarga. Recomiendo algo q"
            ),
            None
        );
        assert_eq!(super::confirmed_review_body(full, full), None);
    }

    #[test]
    fn detector_quad_retains_slope_and_clamps_crop_edges() {
        use oar_ocr_core::processors::{BoundingBox, Point};
        let bounds = BoundingBox::new(vec![
            Point::new(-0.2, 10.0),
            Point::new(90.0, 30.0),
            Point::new(88.0, 50.0),
            Point::new(-0.2, 30.0),
        ]);
        let quad = super::quad_for(&bounds, 100, 60).unwrap();
        assert_eq!(quad.points[0], rust_protocol::PhysicalPoint { x: 0, y: 10 });
        assert_eq!(
            quad.points[1],
            rust_protocol::PhysicalPoint { x: 90, y: 30 }
        );
        assert!(quad.is_within(super::bounds_for(&bounds, 100, 60)));
    }

    #[test]
    fn malformed_detector_quad_is_not_propagated() {
        use oar_ocr_core::processors::{BoundingBox, Point};
        assert_eq!(
            super::quad_for(&BoundingBox::new(vec![Point::new(1.0, 1.0); 4]), 10, 10),
            None
        );
        assert_eq!(
            super::quad_for(
                &BoundingBox::new(vec![Point::new(f32::NAN, 1.0); 4]),
                10,
                10
            ),
            None
        );
    }

    #[test]
    fn quad_corner_order_matches_crop_canonicalization() {
        use oar_ocr_core::processors::{BoundingBox, Point};
        let shuffled = BoundingBox::new(vec![
            Point::new(88.0, 50.0),
            Point::new(0.0, 10.0),
            Point::new(0.0, 30.0),
            Point::new(90.0, 30.0),
        ]);
        let quad = super::quad_for(&shuffled, 100, 60).unwrap();
        assert_eq!(quad.points[0], rust_protocol::PhysicalPoint { x: 0, y: 10 });
        assert_eq!(
            quad.points[1],
            rust_protocol::PhysicalPoint { x: 90, y: 30 }
        );
    }

    #[test]
    fn vertical_quad_follows_the_automatically_rotated_recognition_crop() {
        use oar_ocr_core::processors::BoundingBox;
        let bounds = BoundingBox::from_coords(10.0, 20.0, 30.0, 120.0);
        let quad = super::quad_for(&bounds, 100, 200).unwrap();
        assert_eq!(
            quad.points,
            [
                rust_protocol::PhysicalPoint { x: 30, y: 20 },
                rust_protocol::PhysicalPoint { x: 30, y: 120 },
                rust_protocol::PhysicalPoint { x: 10, y: 120 },
                rust_protocol::PhysicalPoint { x: 10, y: 20 },
            ]
        );
        assert!(quad.is_within(super::bounds_for(&bounds, 100, 200)));
    }

    fn line(text: &str, confidence_milli: u16) -> Option<rust_protocol::OcrLine> {
        Some(rust_protocol::OcrLine {
            text: text.into(),
            bounds: rust_protocol::PhysicalRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            quad: None,
            confidence_milli,
            ocr_readings_disagree: false,
        })
    }

    #[test]
    fn each_line_takes_the_family_that_reads_it_best() {
        let english = super::FamilyRecognition {
            lines: vec![line("Status: rotoBo", 610), line("Settings", 970), None],
            average_confidence: 0.79,
        };
        let slavic = super::FamilyRecognition {
            lines: vec![
                line("Status: готово", 930),
                line("Settings", 900),
                line("Готово", 880),
            ],
            average_confidence: 0.90,
        };
        let (lines, winner) = super::best_reading_per_line(
            &[
                (ModelFamily::English, english),
                (ModelFamily::EasternSlavic, slavic),
            ],
            3,
        );
        let texts = lines
            .iter()
            .map(|line| line.as_ref().map(|(_, line)| line.text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            [Some("Status: готово"), Some("Settings"), Some("Готово")]
        );
        assert_eq!(winner, Some(ModelFamily::EasternSlavic));
    }

    fn auto_word(text: &str, score: u16) -> rust_protocol::OcrLine {
        let mut row = line(text, score).unwrap();
        row.bounds = rust_protocol::PhysicalRect {
            x: 33,
            y: 24,
            width: 89,
            height: 20,
        };
        row.quad = Some(rust_protocol::PhysicalQuad {
            points: [(34, 24), (122, 25), (122, 44), (33, 43)]
                .map(|(x, y)| rust_protocol::PhysicalPoint { x, y }),
        });
        row
    }

    #[test]
    fn auto_recovers_a_separate_cyrillic_heading_on_the_same_pixels() {
        let heading = auto_word("Onécaße", 879);
        let russian = auto_word("Описание", 1000);
        let mut body = auto_word("Keyboard settings", 992);
        body.bounds.y += 48;
        for point in &mut body.quad.as_mut().unwrap().points {
            point.y += 48;
        }
        let mut page = vec![
            Some((ModelFamily::ChineseGeneral, heading.clone())),
            Some((ModelFamily::ChineseGeneral, body.clone())),
        ];
        let candidates = [(
            ModelFamily::EasternSlavic,
            super::FamilyRecognition {
                lines: vec![Some(russian.clone()), None],
                average_confidence: 1.0,
            },
        )];
        super::recover_auto_cyrillic_words(&mut page, &candidates);
        assert_eq!(page[0], Some((ModelFamily::EasternSlavic, russian)));
        assert_eq!(page[1], Some((ModelFamily::ChineseGeneral, body)));
        assert_eq!(page[0].as_ref().unwrap().1.quad, heading.quad);
    }

    #[test]
    fn auto_keeps_supported_latin_words_and_inconclusive_script_readings() {
        let heading = auto_word("Onécaße", 879);
        let russian = auto_word("Описание", 1000);
        let mut other_pixels = russian.clone();
        other_pixels.quad.as_mut().unwrap().points[0].x += 1;
        let mut other_bounds = russian.clone();
        other_bounds.bounds.width += 1;
        let mut no_quad = russian.clone();
        no_quad.quad = None;
        for (original, rival) in [
            (auto_word("Straße", 987), russian.clone()),
            (auto_word("descripción", 992), auto_word("Приложение", 1000)),
            (auto_word("USB-C", 835), russian.clone()),
            (auto_word("12/30", 800), russian.clone()),
            (auto_word("Hola mundo", 850), russian.clone()),
            (heading.clone(), auto_word("СОРТА", 1000)),
            (heading.clone(), auto_word("СОББА", 1000)),
            (heading.clone(), auto_word("Описание", 960)),
            (heading.clone(), other_pixels),
            (heading.clone(), other_bounds),
            (heading.clone(), no_quad),
            (auto_word("Onécaße", 900), auto_word("Описание", 985)),
        ] {
            assert!(
                !super::auto_cyrillic_word(&original, &rival),
                "{original:?} {rival:?}"
            );
        }
        let mut page = vec![
            Some((ModelFamily::ChineseGeneral, heading.clone())),
            Some((
                ModelFamily::ChineseGeneral,
                auto_word("Keyboard settings", 998),
            )),
        ];
        let mut candidates = [
            (
                ModelFamily::EasternSlavic,
                super::FamilyRecognition {
                    lines: vec![Some(russian), None],
                    average_confidence: 1.0,
                },
            ),
            (
                ModelFamily::Latin,
                super::FamilyRecognition {
                    lines: vec![Some(auto_word("Onécaße", 980)), None],
                    average_confidence: 0.98,
                },
            ),
        ];
        super::recover_auto_cyrillic_words(&mut page, &candidates);
        assert_eq!(page[0].as_ref().unwrap().1, heading);
        candidates[1].1.lines[0] = Some(auto_word("Descripción", 993));
        super::recover_auto_cyrillic_words(&mut page, &candidates);
        assert_eq!(page[0].as_ref().unwrap().1, heading);
        super::recover_auto_cyrillic_words(&mut page[..1], &candidates[..1]);
        assert_eq!(page[0].as_ref().unwrap().1, heading);
    }

    fn dispute_crop(has_word_gaps: bool) -> super::CroppedLine {
        use image::{Rgb, RgbImage};
        use oar_ocr_core::processors::BoundingBox;
        let mut image = RgbImage::from_pixel(68, 16, Rgb([255; 3]));
        if has_word_gaps {
            for word in 0..5 {
                for x in 4 + word * 12..11 + word * 12 {
                    for y in 3..12 {
                        image.put_pixel(x, y, Rgb([0; 3]));
                    }
                }
            }
        }
        super::CroppedLine {
            bounds: BoundingBox::from_coords(0., 0., 68., 16.),
            image: std::sync::Arc::new(image),
        }
    }

    #[test]
    fn missing_geometry_and_word_reread_budget_do_not_hide_disagreement() {
        let count = super::WORD_REREAD_LIMIT + 2;
        let crops = (0..count)
            .map(|index| dispute_crop(index != 0))
            .collect::<Vec<_>>();
        let family = |text, score| super::FamilyRecognition {
            lines: vec![line(text, score); count],
            average_confidence: f32::from(score) / 1000.,
        };
        let families = [
            (
                ModelFamily::English,
                family("Status: rotoBo — build 42", 979),
            ),
            (
                ModelFamily::EasternSlavic,
                family("Status: готово — build 42", 969),
            ),
        ];
        let (mut selected, _) = super::best_reading_per_line(&families, count);
        let review = super::prepare_word_rereads(
            &crops,
            &families,
            &mut selected,
            &crate::CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            review
                .disputes
                .iter()
                .map(|dispute| dispute.line_index)
                .collect::<Vec<_>>(),
            (1..=super::WORD_REREAD_LIMIT).collect::<Vec<_>>()
        );
        assert!(
            review
                .first_disputed_byte
                .iter()
                .all(|&start| start == Some("Status: ".len()))
        );
        for (_, row) in selected.into_iter().flatten() {
            assert!(row.ocr_readings_disagree);
            assert_eq!(row.confidence_milli, 979);
            assert_eq!(row.text, "Status: rotoBo — build 42");
        }
    }

    #[test]
    fn isolated_word_resolves_only_a_confirmed_reading() {
        let input = "Status: rotoBo — build 42";
        let start = input.find("rotoBo").unwrap();
        for (original, alternative, word, score, unresolved) in [
            (("rotoBo", 988), ("готово", 984), "rotoBo", 979, true),
            (("rotoBo", 990), ("готово", 899), "rotoBo", 979, false),
            (("rotoBo", 894), ("готово", 969), "готово", 969, false),
            (("готово", 973), ("готово", 971), "готово", 971, false),
            (("rotoBo", 970), ("rotoBo", 975), "rotoBo", 979, false),
            (("otro", 990), ("другое", 991), "rotoBo", 979, true),
        ] {
            let mut row = line(input, 979).unwrap();
            row.ocr_readings_disagree = true;
            super::resolve_word_reread(
                &mut row,
                start..start + "rotoBo".len(),
                "готово",
                &(original.0.into(), original.1),
                &(alternative.0.into(), alternative.1),
            );
            assert_eq!(row.text, input.replace("rotoBo", word));
            assert_eq!(row.confidence_milli, score);
            assert_eq!(row.ocr_readings_disagree, unresolved);
        }
    }

    #[test]
    fn multiple_distinct_rival_words_are_not_resolved_by_choosing_the_first() {
        let crop = dispute_crop(true);
        let family = |text: &str, score| super::FamilyRecognition {
            lines: vec![line(text, score)],
            average_confidence: 0.97,
        };
        let families = [
            (
                ModelFamily::EasternSlavic,
                family("Status: готово — build 42", 979),
            ),
            (
                ModelFamily::English,
                family("Status: RotoBo — build 42", 974),
            ),
            (ModelFamily::Latin, family("Status: FOTOBQ — build 42", 967)),
        ];
        let (mut selected, _) = super::best_reading_per_line(&families, 1);
        let review = super::prepare_word_rereads(
            std::slice::from_ref(&crop),
            &families,
            &mut selected,
            &crate::CancellationToken::new(),
        )
        .unwrap();
        assert!(review.disputes.is_empty());
        assert!(selected[0].as_ref().unwrap().1.ocr_readings_disagree);
        for (other, score) in [
            ("Status: готово — build 42", 975),
            ("Status: RotoBo — build 42", 700),
            ("Status: RotoBo — build 24", 970),
        ] {
            let families = [
                (
                    ModelFamily::EasternSlavic,
                    family("Status: готово — build 42", 979),
                ),
                (ModelFamily::English, family(other, score)),
            ];
            let (mut selected, _) = super::best_reading_per_line(&families, 1);
            let review = super::prepare_word_rereads(
                std::slice::from_ref(&crop),
                &families,
                &mut selected,
                &crate::CancellationToken::new(),
            )
            .unwrap();
            assert!(review.disputes.is_empty());
            assert!(!selected[0].as_ref().unwrap().1.ocr_readings_disagree);
        }
    }

    #[test]
    fn word_dispute_preserves_context_spacing_and_byte_offsets() {
        let mut selected = line("Status:  rotoBo — build 42", 979).unwrap();
        let alternative = line("Status: готово — build 42", 969).unwrap();
        let (range, replacement, word_count, index) = super::disputed_word(
            ModelFamily::English,
            &selected,
            ModelFamily::EasternSlavic,
            &alternative,
        )
        .unwrap();
        assert_eq!(
            (&selected.text[range.clone()], word_count, index),
            ("rotoBo", 5, 1)
        );
        selected.text.replace_range(range, replacement);
        assert_eq!(selected.text, "Status:  готово — build 42");

        let alternative = line("Status: RotoBo — build 42", 969).unwrap();
        let (range, replacement, ..) = super::disputed_word(
            ModelFamily::EasternSlavic,
            &selected,
            ModelFamily::English,
            &alternative,
        )
        .unwrap();
        assert_eq!((&selected.text[range], replacement), ("готово", "RotoBo"));
    }

    #[test]
    fn word_dispute_requires_one_alphabetic_difference_with_matching_anchors() {
        for (original, alternative) in [
            ("Status: rotoBo — build 42", "Status: готово — build 24"),
            ("Status: rotoBo — build 42", "Status: готово — билд 42"),
            ("Status: RotoB0 — build 42", "Status: готово — build 42"),
            ("Status: RotoBo.exe — build 42", "Status: готово — build 42"),
            ("Status: rotoBo", "Status: готово"),
            ("Status: rotoBo — build 42", "Status: готовы — сборка 42"),
        ] {
            assert!(
                super::disputed_word(
                    ModelFamily::English,
                    &line(original, 979).unwrap(),
                    ModelFamily::EasternSlavic,
                    &line(alternative, 969).unwrap(),
                )
                .is_none(),
                "{original:?} vs {alternative:?}"
            );
        }
    }

    #[test]
    fn isolated_word_must_confirm_exact_replacement_with_large_confidence_margin() {
        let latin = ("TOTOBO".into(), 898);
        assert!(super::confirmed_word(
            "готово",
            &latin,
            &("готово".into(), 979)
        ));
        assert!(!super::confirmed_word(
            "готово",
            &latin,
            &("готовы".into(), 979)
        ));
        assert!(!super::confirmed_word(
            "готово",
            &latin,
            &("готово".into(), 929)
        ));
        assert!(!super::confirmed_word(
            "готово",
            &("RotoBo".into(), 987),
            &("готово".into(), 999)
        ));
    }

    #[test]
    fn quotes_nominate_only_executable_names_with_an_ambiguous_uppercase_word() {
        let text = "ejecutar \"MiNl KeyBoard.exe\" en";
        let span = super::quoted_file_span(text).unwrap();
        assert_eq!(&text[span], "\"MiNl KeyBoard.exe\"");
        for original in [
            "ejecutar \"Mini KeyBoard.exe\" en",
            "ejecutar \"Minl KeyBoard.exe\" en",
            "ejecutar \"MINI KeyBoard.exe\" en",
            "ejecutar MiNl KeyBoard.exe en",
            "ejecutar \"MiNl notes.txt\" en",
            "ejecutar \"\\MiNl KeyBoard.exe\" en",
        ] {
            assert!(super::quoted_file_span(original).is_none(), "{original}");
        }
    }

    #[test]
    fn isolated_filename_reading_leaves_every_unambiguous_letter_unchanged() {
        let original = "MiNl KeyBoard.exe";
        let verified = [("\"MINI KeyBoard.exe\"".into(), 0.997)];
        assert_eq!(
            super::confirmed_filename_reading(original, &verified),
            Some(("MINI KeyBoard.exe", 997))
        );
        for (name, confidence) in [
            ("MINI Keyboard.exe", 0.999),
            ("MINI KeyBoard.EXE", 0.999),
            ("MINI KeyBoard.dll", 0.999),
            ("MINI KeyBoard.exe", 0.91),
            ("MiNl KeyBoard.exe", 0.999),
        ] {
            assert!(
                super::confirmed_filename_reading(original, &[(name.into(), confidence)]).is_none()
            );
        }
    }

    #[test]
    fn central_european_and_turkish_languages_share_one_latin_recognizer() {
        for code in ["pl", "cs", "tr"] {
            assert_eq!(ModelFamily::for_language(code), Some(ModelFamily::Latin));
        }
        assert_eq!(
            preferred_model_families(&["pl".into(), "cs".into(), "tr".into()]),
            [("pl".into(), ModelFamily::Latin)]
        );
    }

    #[test]
    fn preferred_languages_sharing_one_family_do_not_label_ambiguous_text() {
        for (languages, family, text) in [
            (
                &["pl", "cs", "tr"][..],
                ModelFamily::Latin,
                "Otevřete nastavení a uložte změny.",
            ),
            (
                &["zh-Hans", "ja"][..],
                ModelFamily::ChineseGeneral,
                "選択した画面領域を翻訳",
            ),
        ] {
            let languages = languages
                .iter()
                .map(|language| (*language).to_owned())
                .collect::<Vec<_>>();
            let lines = [line(text, 950).map(|line| (family, line))];
            assert_eq!(
                super::preferred_language_hint(&languages, &[family], &lines),
                None
            );
            assert_eq!(
                super::preferred_language_hint(&languages, &[family], &[]),
                None
            );
        }
    }

    #[test]
    fn preferred_language_hint_keeps_the_first_variant_and_ignores_unpreferred_readings() {
        let family = ModelFamily::Latin;
        let lines = [line("Abra as configurações.", 950).map(|line| (family, line))];
        let fallback = [line("保存", 950).map(|line| (ModelFamily::ChineseGeneral, line))];
        for (first, variant) in [("pt-BR", "pt-PT"), ("pt-PT", "PT_br")] {
            let languages = [first.to_owned(), variant.to_owned()];
            assert_eq!(
                super::preferred_language_hint(&languages, &[family], &lines).as_deref(),
                Some(first)
            );
            assert_eq!(
                super::preferred_language_hint(&languages, &[family], &[]).as_deref(),
                Some(first)
            );
            assert_eq!(
                super::preferred_language_hint(&languages, &[family], &fallback),
                None
            );
        }
    }

    #[test]
    fn unsupported_language_has_no_model_family() {
        assert_eq!(ModelFamily::for_language("xx"), None);
    }

    #[test]
    fn arabic_visual_order_is_restored_to_logical_order() {
        assert_eq!(
            postprocess_text(ModelFamily::Arabic, "ةيمويلا كماهم"),
            "مهامك اليومية"
        );
    }

    #[test]
    fn preferred_languages_keep_both_directions_without_duplicate_models() {
        assert_eq!(
            preferred_model_families(&["en".into(), "ru".into(), "uk".into()]),
            vec![
                ("en".into(), ModelFamily::English),
                ("ru".into(), ModelFamily::EasternSlavic),
            ]
        );
    }
}

#[cfg(test)]
mod detection_limit_probe {
    use std::{sync::Arc, time::Instant};

    use rust_protocol::OcrLanguagePolicy;

    use super::{PpOcrAdapter, PpOcrModelPaths, detector_config};
    use crate::{CancellationToken, OcrEngine};

    fn list(name: &str, default: &str) -> Vec<String> {
        std::env::var(name)
            .unwrap_or_else(|_| default.to_owned())
            .split(',')
            .map(str::to_owned)
            .collect()
    }

    /// Opt-in: runs the real models on one image with several detector
    /// settings. SAYFLEX_OCR_PROBE_BUNDLE = installed OCR bundle,
    /// SAYFLEX_OCR_PROBE_IMAGE = PNG; optional SAYFLEX_OCR_PROBE_LIMITS,
    /// SAYFLEX_OCR_PROBE_BOX (box thresholds), SAYFLEX_OCR_PROBE_SCORE and
    /// SAYFLEX_OCR_PROBE_LANGS (comma lists; empty LANGS = automatic).
    #[test]
    #[ignore = "opt-in: needs the OCR model bundle and a probe image"]
    fn compare_detection_limits_on_a_probe_image() {
        let bundle = std::env::var_os("SAYFLEX_OCR_PROBE_BUNDLE").expect("bundle");
        let image = std::env::var_os("SAYFLEX_OCR_PROBE_IMAGE").expect("image");
        let image = image::open(image).expect("probe image").to_rgba8();
        let paths = PpOcrModelPaths::from_bundle_root(bundle.into());
        let languages = list("SAYFLEX_OCR_PROBE_LANGS", "")
            .into_iter()
            .filter(|language| !language.is_empty())
            .collect::<Vec<_>>();
        let policy = if languages.is_empty() {
            OcrLanguagePolicy::Auto
        } else {
            OcrLanguagePolicy::Prefer(languages)
        };
        for limit in list("SAYFLEX_OCR_PROBE_LIMITS", "960,1600,2560") {
            for box_threshold in list("SAYFLEX_OCR_PROBE_BOX", "0.6") {
                for score_threshold in list("SAYFLEX_OCR_PROBE_SCORE", "0.3") {
                    let mut config = detector_config(limit.parse().unwrap());
                    config.box_threshold = box_threshold.parse().unwrap();
                    config.score_threshold = score_threshold.parse().unwrap();
                    let adapter = PpOcrAdapter::load_with_detector(&paths, config).unwrap();
                    let engine = OcrEngine::new(Arc::new(adapter));
                    // Warm-up, then timed run.
                    let _ = engine.recognize(&image, &policy, &CancellationToken::default());
                    let started = Instant::now();
                    let document = engine
                        .recognize(&image, &policy, &CancellationToken::default())
                        .unwrap();
                    let elapsed = started.elapsed();
                    let mut texts = document
                        .lines
                        .iter()
                        .map(|line| {
                            format!(
                                "{}@{},{}w{}h{} c{}",
                                line.text,
                                line.bounds.x,
                                line.bounds.y,
                                line.bounds.width,
                                line.bounds.height,
                                line.confidence_milli
                            )
                        })
                        .collect::<Vec<_>>();
                    texts.sort();
                    eprintln!(
                        "limit {limit} box {box_threshold} score {score_threshold}: {} lines in {elapsed:?}",
                        document.lines.len()
                    );
                    for text in texts {
                        eprintln!("    {text}");
                    }
                    // Visual rows exactly as the desktop builds its screen
                    // blocks, as tab-separated text for fixture scripts.
                    let reconstructed = crate::reconstruct_text(&document.lines, 350).unwrap();
                    let rows = crate::reconstruct_visual_rows(&reconstructed.elements);
                    if let Some(output) = std::env::var_os("SAYFLEX_OCR_PROBE_OUTPUT_JSON") {
                        // A single detector configuration gives one deterministic
                        // replay file, with no profile or screenshot-store writes.
                        let blocks = crate::reconstruct_visual_paragraphs(&rows)
                            .into_iter()
                            .enumerate()
                            .map(|(index, row)| rust_protocol::ScreenTextBlock {
                                block_id: format!("screen-block-{index:04}").into(),
                                source_text: row.text,
                                bounds: row.bounds,
                                quad: row.quad,
                                fragments: row.fragments,
                                fragment_quads: row.fragment_quads,
                                confidence_milli: row.confidence_milli,
                                ocr_readings_disagree: row.ocr_readings_disagree,
                            })
                            .collect::<Vec<_>>();
                        let rows = rows.iter().map(|row| serde_json::json!({
                            "text": row.text, "bounds": row.bounds, "quad": row.quad,
                            "fragments": row.fragments, "fragment_quads": row.fragment_quads,
                            "confidence_milli": row.confidence_milli,
                            "ocr_readings_disagree": row.ocr_readings_disagree,
                        })).collect::<Vec<_>>();
                        let value = serde_json::json!({
                            "width": image.width(), "height": image.height(),
                            "limit": limit, "lines": document.lines, "rows": rows, "blocks": blocks,
                        });
                        std::fs::write(output, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
                    }
                    for row in rows {
                        let rect = |r: &rust_protocol::PhysicalRect| {
                            format!("{},{},{},{}", r.x, r.y, r.width, r.height)
                        };
                        eprintln!(
                            "ROW	{}	{}	{}	{}",
                            row.text,
                            rect(&row.bounds),
                            row.fragments.iter().map(rect).collect::<Vec<_>>().join(";"),
                            row.confidence_milli
                        );
                    }
                }
            }
        }
    }
}
