use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use image::RgbImage;
use oar_ocr::oarocr::{OAROCR, OAROCRBuilder};
use rust_protocol::OcrLanguagePolicy;
use serde::{Deserialize, Serialize};

use super::metrics::{normalized_cer, paragraph_normalize};
use super::{
    Args, Fixture, WorkerSession, application_text, require_file, sha256_file, worker_lines,
};

const PPOCR_SOURCE: &str =
    "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.9.2/onnx/PP-OCRv5";
const TESSERACT_SOURCE: &str = "https://github.com/tesseract-ocr/tesseract";
const WINDOWS_OCR_SOURCE: &str = "Windows.Media.Ocr (installed Windows language packs)";
const SAYFLEX_WORKER_SOURCE: &str = "SayFlex.Ocr.exe JSON worker protocol";

#[derive(Debug, Deserialize)]
struct ModelArtifactManifest {
    schema_version: u32,
    artifacts: Vec<ModelArtifact>,
}

#[derive(Debug, Deserialize)]
struct ModelArtifact {
    name: String,
    sha256: String,
    url: String,
}

#[derive(Debug, Serialize)]
struct BenchmarkRow<'a> {
    engine: &'a str,
    fixture: &'a str,
    language: &'a str,
    category: &'a str,
    iteration: u32,
    expected_text: &'a str,
    recognized_text: String,
    normalized_char_distance: Option<f64>,
    exact_match: Option<bool>,
    elapsed_ms: Option<f64>,
    working_set_bytes: Option<u64>,
    peak_working_set_bytes: Option<u64>,
    worker_generation: Option<u32>,
    available: bool,
    failure: Option<String>,
    license: &'a str,
    source: &'a str,
}

#[derive(Debug)]
struct Recognition {
    text: String,
    elapsed_ms: f64,
    working_set_bytes: Option<u64>,
    peak_working_set_bytes: Option<u64>,
}

trait Candidate {
    fn name(&self) -> &'static str;
    fn license(&self) -> &'static str;
    fn source(&self) -> &'static str;
    fn recognize(&self, fixture: &Fixture, image_path: &Path) -> Result<Recognition>;

    fn restart_after_warmup(&self) -> Result<()> {
        Ok(())
    }

    fn worker_generation(&self) -> Option<u32> {
        None
    }
}

pub(super) fn run(
    args: &Args,
    fixtures: &[Fixture],
    fixture_root: &Path,
    writer: &mut impl Write,
) -> Result<()> {
    let models = args.models.as_deref().context("--models is required")?;
    let artifacts = args
        .model_artifacts
        .as_deref()
        .context("--model-artifacts is required")?;
    let ppocr =
        ensure_model_artifacts(artifacts, models).and_then(|()| PpOcrCandidate::new(models));
    let candidates: Vec<Box<dyn Candidate>> = vec![
        candidate_or_unavailable(
            "sayflex-ocr-worker-cpu",
            "Apache-2.0",
            SAYFLEX_WORKER_SOURCE,
            WorkerCandidate::new(args.ocr_worker.clone(), args.ocr_bundle.clone()),
        ),
        candidate_or_unavailable("ppocr-v5-onnx-cpu", "Apache-2.0", PPOCR_SOURCE, ppocr),
        candidate_or_unavailable(
            "tesseract-5",
            "Apache-2.0",
            TESSERACT_SOURCE,
            TesseractCandidate::new(args.tesseract_exe.clone(), args.tessdata.clone()),
        ),
        candidate_or_unavailable(
            "windows-media-ocr",
            "Windows component; benchmark-only comparator",
            WINDOWS_OCR_SOURCE,
            WindowsOcrCandidate::new(),
        ),
    ];

    // Warm every available language-family pipeline without polluting measured rows.
    for candidate in &candidates {
        for fixture in fixtures {
            let path = fixture_root.join(&fixture.file);
            let _ = candidate.recognize(fixture, &path);
        }
        candidate
            .restart_after_warmup()
            .with_context(|| format!("restart {} after warmup", candidate.name()))?;
    }

    for iteration in 0..args.iterations {
        for candidate in &candidates {
            for fixture in fixtures {
                let image_path = fixture_root.join(&fixture.file);
                let row = match candidate.recognize(fixture, &image_path) {
                    Ok(recognition) => {
                        let actual = paragraph_normalize(&recognition.text);
                        let expected = paragraph_normalize(&fixture.expected);
                        BenchmarkRow {
                            engine: candidate.name(),
                            fixture: &fixture.file,
                            language: &fixture.language,
                            category: &fixture.category,
                            iteration,
                            expected_text: &fixture.expected,
                            normalized_char_distance: Some(normalized_cer(&expected, &actual)),
                            exact_match: Some(actual == expected),
                            recognized_text: actual,
                            elapsed_ms: Some(recognition.elapsed_ms),
                            working_set_bytes: recognition.working_set_bytes,
                            peak_working_set_bytes: recognition.peak_working_set_bytes,
                            worker_generation: candidate.worker_generation(),
                            available: true,
                            failure: None,
                            license: candidate.license(),
                            source: candidate.source(),
                        }
                    }
                    Err(error) => BenchmarkRow {
                        engine: candidate.name(),
                        fixture: &fixture.file,
                        language: &fixture.language,
                        category: &fixture.category,
                        iteration,
                        expected_text: &fixture.expected,
                        recognized_text: String::new(),
                        normalized_char_distance: None,
                        exact_match: None,
                        elapsed_ms: None,
                        working_set_bytes: None,
                        peak_working_set_bytes: None,
                        worker_generation: candidate.worker_generation(),
                        available: false,
                        failure: Some(format!("{error:#}")),
                        license: candidate.license(),
                        source: candidate.source(),
                    },
                };
                serde_json::to_writer(&mut *writer, &row)?;
                writer.write_all(b"\n")?;
            }
        }
    }
    writer.flush()?;
    Ok(())
}

impl WorkerSession {
    fn recognize(&mut self, fixture: &Fixture, image_path: &Path) -> Result<Recognition> {
        let image = image::open(image_path)
            .with_context(|| format!("decode {}", image_path.display()))?
            .to_rgba8();
        let language_policy = if fixture.language == "auto" {
            OcrLanguagePolicy::Auto
        } else {
            OcrLanguagePolicy::Prefer(vec![fixture.language.clone()])
        };
        let (request_id, event, wall_time) = self.read_image(&image, language_policy)?;
        let (lines, elapsed_ms) = worker_lines(request_id, event, wall_time)?;
        let (working_set, peak_working_set) = process_memory(self.child.id());
        Ok(Recognition {
            text: application_text(&lines),
            elapsed_ms,
            working_set_bytes: working_set,
            peak_working_set_bytes: peak_working_set,
        })
    }
}

struct WorkerCandidate {
    executable: PathBuf,
    bundle: PathBuf,
    session: Mutex<WorkerSession>,
    generation: std::sync::atomic::AtomicU32,
}

impl WorkerCandidate {
    fn new(executable: Option<PathBuf>, bundle: Option<PathBuf>) -> Result<Self> {
        let executable = executable.ok_or_else(|| anyhow!("--ocr-worker was not supplied"))?;
        let bundle = bundle.ok_or_else(|| anyhow!("--ocr-bundle was not supplied"))?;
        let session = WorkerSession::spawn(&executable, &bundle)?;
        Ok(Self {
            executable,
            bundle,
            session: Mutex::new(session),
            generation: std::sync::atomic::AtomicU32::new(1),
        })
    }
}

impl Candidate for WorkerCandidate {
    fn name(&self) -> &'static str {
        "sayflex-ocr-worker-cpu"
    }

    fn license(&self) -> &'static str {
        "Apache-2.0"
    }

    fn source(&self) -> &'static str {
        SAYFLEX_WORKER_SOURCE
    }

    fn recognize(&self, fixture: &Fixture, image_path: &Path) -> Result<Recognition> {
        self.session
            .lock()
            .map_err(|_| anyhow!("OCR worker session lock was poisoned"))?
            .recognize(fixture, image_path)
    }

    fn restart_after_warmup(&self) -> Result<()> {
        let replacement = WorkerSession::spawn(&self.executable, &self.bundle)?;
        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow!("OCR worker session lock was poisoned"))?;
        session.shutdown();
        *session = replacement;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn worker_generation(&self) -> Option<u32> {
        Some(self.generation.load(std::sync::atomic::Ordering::SeqCst))
    }
}

#[cfg(windows)]
fn process_memory(pid: u32) -> (Option<u64>, Option<u64>) {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ},
        },
    };
    // SAFETY: the handle is opened read-only and closed before returning; the
    // counter pointer targets an initialized structure of the advertised size.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if process.is_null() {
            return (None, None);
        }
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let ok = K32GetProcessMemoryInfo(
            process,
            &mut counters,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        );
        CloseHandle(process);
        if ok == 0 {
            (None, None)
        } else {
            (
                Some(counters.WorkingSetSize as u64),
                Some(counters.PeakWorkingSetSize as u64),
            )
        }
    }
}

#[cfg(not(windows))]
fn process_memory(_pid: u32) -> (Option<u64>, Option<u64>) {
    (None, None)
}

fn ensure_model_artifacts(manifest_path: &Path, model_root: &Path) -> Result<()> {
    let bytes = fs::read(manifest_path)
        .with_context(|| format!("read model artifact manifest {}", manifest_path.display()))?;
    let manifest: ModelArtifactManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse model artifact manifest {}", manifest_path.display()))?;
    if manifest.schema_version != 1 {
        bail!(
            "unsupported model artifact manifest schema {}",
            manifest.schema_version
        );
    }
    fs::create_dir_all(model_root)
        .with_context(|| format!("create model cache {}", model_root.display()))?;

    for artifact in manifest.artifacts {
        let destination = model_root.join(&artifact.name);
        if destination.is_file() {
            let actual = sha256_file(&destination)?;
            if actual == artifact.sha256 {
                continue;
            }
            bail!(
                "cached model hash mismatch for {}: expected {}, got {}",
                destination.display(),
                artifact.sha256,
                actual
            );
        }

        let partial = model_root.join(format!(".{}.download", artifact.name));
        let download_result = (|| -> Result<()> {
            let mut response = ureq::get(&artifact.url)
                .call()
                .with_context(|| format!("download {}", artifact.url))?;
            let mut output =
                File::create(&partial).with_context(|| format!("create {}", partial.display()))?;
            std::io::copy(&mut response.body_mut().as_reader(), &mut output)
                .with_context(|| format!("write {}", partial.display()))?;
            output.sync_all()?;
            let actual = sha256_file(&partial)?;
            if actual != artifact.sha256 {
                bail!(
                    "downloaded model hash mismatch for {}: expected {}, got {}",
                    artifact.name,
                    artifact.sha256,
                    actual
                );
            }
            fs::rename(&partial, &destination).with_context(|| {
                format!(
                    "atomically move {} to {}",
                    partial.display(),
                    destination.display()
                )
            })?;
            Ok(())
        })();
        if download_result.is_err() {
            let _ = fs::remove_file(&partial);
        }
        download_result?;
    }
    Ok(())
}

fn candidate_or_unavailable<T>(
    name: &'static str,
    license: &'static str,
    source: &'static str,
    candidate: Result<T>,
) -> Box<dyn Candidate>
where
    T: Candidate + 'static,
{
    match candidate {
        Ok(candidate) => Box::new(candidate),
        Err(error) => Box::new(UnavailableCandidate {
            name,
            license,
            source,
            reason: format!("{error:#}"),
        }),
    }
}

struct UnavailableCandidate {
    name: &'static str,
    license: &'static str,
    source: &'static str,
    reason: String,
}

impl Candidate for UnavailableCandidate {
    fn name(&self) -> &'static str {
        self.name
    }

    fn license(&self) -> &'static str {
        self.license
    }

    fn source(&self) -> &'static str {
        self.source
    }

    fn recognize(&self, _fixture: &Fixture, _image_path: &Path) -> Result<Recognition> {
        bail!("{}", self.reason)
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

    fn for_language(language: &str) -> Self {
        match language {
            "en" => Self::English,
            "es" | "pt-BR" | "de" | "fr" | "it" => Self::Latin,
            "ru" | "uk" | "auto" => Self::EasternSlavic,
            "zh-Hans" | "zh-Hant" | "ja" => Self::ChineseGeneral,
            "ko" => Self::Korean,
            "hi" => Self::Devanagari,
            "ar" => Self::Arabic,
            _ => Self::English,
        }
    }

    fn recognizer(self) -> (&'static str, &'static str) {
        match self {
            Self::English => ("en_PP-OCRv5_rec_mobile.onnx", "ppocrv5_en_dict.txt"),
            Self::Latin => ("latin_PP-OCRv5_rec_mobile.onnx", "ppocrv5_latin_dict.txt"),
            Self::EasternSlavic => ("eslav_PP-OCRv5_rec_mobile.onnx", "ppocrv5_eslav_dict.txt"),
            Self::ChineseGeneral => ("ch_PP-OCRv5_rec_mobile.onnx", "ppocrv5_dict.txt"),
            Self::Korean => ("korean_PP-OCRv5_rec_mobile.onnx", "ppocrv5_korean_dict.txt"),
            Self::Devanagari => (
                "devanagari_PP-OCRv5_rec_mobile.onnx",
                "ppocrv5_devanagari_dict.txt",
            ),
            Self::Arabic => ("arabic_PP-OCRv5_rec_mobile.onnx", "ppocrv5_arabic_dict.txt"),
        }
    }
}

struct PpOcrCandidate {
    pipelines: HashMap<ModelFamily, OAROCR>,
}

impl PpOcrCandidate {
    fn new(models: &Path) -> Result<Self> {
        let detector = models.join("ch_PP-OCRv5_det_mobile.onnx");
        require_file(&detector)?;
        let mut pipelines = HashMap::new();
        for family in ModelFamily::ALL {
            let (recognizer_name, dictionary_name) = family.recognizer();
            let recognizer = models.join(recognizer_name);
            let dictionary = models.join(dictionary_name);
            require_file(&recognizer)?;
            require_file(&dictionary)?;
            let pipeline = OAROCRBuilder::new(&detector, &recognizer, &dictionary)
                .build()
                .with_context(|| format!("build PP-OCRv5 {family:?} pipeline"))?;
            pipelines.insert(family, pipeline);
        }
        Ok(Self { pipelines })
    }
}

impl Candidate for PpOcrCandidate {
    fn name(&self) -> &'static str {
        "ppocr-v5-onnx-cpu"
    }

    fn license(&self) -> &'static str {
        "Apache-2.0"
    }

    fn source(&self) -> &'static str {
        PPOCR_SOURCE
    }

    fn recognize(&self, fixture: &Fixture, image_path: &Path) -> Result<Recognition> {
        let image: RgbImage = image::open(image_path)
            .with_context(|| format!("decode {}", image_path.display()))?
            .to_rgb8();
        let pipeline = self
            .pipelines
            .get(&ModelFamily::for_language(&fixture.language))
            .ok_or_else(|| anyhow!("no PP-OCR pipeline for {}", fixture.language))?;
        let started = Instant::now();
        let result = pipeline
            .predict(vec![image])
            .context("PP-OCR inference failed")?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("PP-OCR returned no image result"))?;
        Ok(Recognition {
            text: postprocess_recognized_text(&fixture.language, &result.concatenated_text("\n")),
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            working_set_bytes: None,
            peak_working_set_bytes: None,
        })
    }
}

struct TesseractCandidate {
    executable: PathBuf,
    tessdata: PathBuf,
}

impl TesseractCandidate {
    fn new(executable: Option<PathBuf>, tessdata: Option<PathBuf>) -> Result<Self> {
        let executable = executable.ok_or_else(|| anyhow!("--tesseract-exe was not supplied"))?;
        let tessdata = tessdata.ok_or_else(|| anyhow!("--tessdata was not supplied"))?;
        require_file(&executable)?;
        if !tessdata.is_dir() {
            bail!(
                "Tesseract tessdata directory not found: {}",
                tessdata.display()
            );
        }
        let status = Command::new(&executable)
            .arg("--version")
            .status()
            .context("run Tesseract version probe")?;
        if !status.success() {
            bail!("Tesseract version probe exited with {status}");
        }
        Ok(Self {
            executable,
            tessdata,
        })
    }

    fn language_code(language: &str) -> &'static str {
        match language {
            "en" => "eng",
            "ru" => "rus",
            "uk" => "ukr",
            "es" => "spa",
            "pt-BR" => "por",
            "de" => "deu",
            "fr" => "fra",
            "it" => "ita",
            "zh-Hans" => "chi_sim",
            "zh-Hant" => "chi_tra",
            "ja" => "jpn",
            "ko" => "kor",
            "hi" => "hin",
            "ar" => "ara",
            "auto" => "eng+rus",
            _ => "eng",
        }
    }
}

impl Candidate for TesseractCandidate {
    fn name(&self) -> &'static str {
        "tesseract-5"
    }

    fn license(&self) -> &'static str {
        "Apache-2.0"
    }

    fn source(&self) -> &'static str {
        TESSERACT_SOURCE
    }

    fn recognize(&self, fixture: &Fixture, image_path: &Path) -> Result<Recognition> {
        let languages = Self::language_code(&fixture.language);
        for language in languages.split('+') {
            require_file(&self.tessdata.join(format!("{language}.traineddata")))?;
        }
        let started = Instant::now();
        let output = Command::new(&self.executable)
            .arg(image_path)
            .arg("stdout")
            .arg("--tessdata-dir")
            .arg(&self.tessdata)
            .arg("-l")
            .arg(languages)
            .arg("--psm")
            .arg("6")
            .output()
            .context("run Tesseract")?;
        if !output.status.success() {
            bail!(
                "Tesseract failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Recognition {
            text: String::from_utf8(output.stdout).context("Tesseract emitted non-UTF-8")?,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            working_set_bytes: None,
            peak_working_set_bytes: None,
        })
    }
}

struct WindowsOcrCandidate;

impl WindowsOcrCandidate {
    fn new() -> Result<Self> {
        if !has_package_identity() {
            bail!("benchmark process has no Windows package identity");
        }
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.context("initialize WinRT MTA")?;
        Ok(Self)
    }
}

impl Candidate for WindowsOcrCandidate {
    fn name(&self) -> &'static str {
        "windows-media-ocr"
    }

    fn license(&self) -> &'static str {
        "Windows component; benchmark-only comparator"
    }

    fn source(&self) -> &'static str {
        WINDOWS_OCR_SOURCE
    }

    fn recognize(&self, fixture: &Fixture, image_path: &Path) -> Result<Recognition> {
        use windows::Globalization::Language;
        use windows::Graphics::Imaging::BitmapDecoder;
        use windows::Media::Ocr::OcrEngine;
        use windows::Storage::{FileAccessMode, StorageFile};
        use windows::core::HSTRING;

        let canonical = image_path
            .canonicalize()
            .with_context(|| format!("canonicalize {}", image_path.display()))?;
        let hpath = HSTRING::from(canonical.to_string_lossy().as_ref());
        let file = StorageFile::GetFileFromPathAsync(&hpath)?.join()?;
        let stream = file.OpenAsync(FileAccessMode::Read)?.join()?;
        let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
        let bitmap = decoder.GetSoftwareBitmapAsync()?.join()?;
        let engine = if fixture.language == "auto" {
            OcrEngine::TryCreateFromUserProfileLanguages()?
        } else {
            let language = Language::CreateLanguage(&HSTRING::from(fixture.language.as_str()))?;
            if !OcrEngine::IsLanguageSupported(&language)? {
                bail!(
                    "Windows OCR language pack is unavailable: {}",
                    fixture.language
                );
            }
            OcrEngine::TryCreateFromLanguage(&language)?
        };
        let started = Instant::now();
        let result = engine.RecognizeAsync(&bitmap)?.join()?;
        Ok(Recognition {
            text: result.Text()?.to_string(),
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            working_set_bytes: None,
            peak_working_set_bytes: None,
        })
    }
}

fn has_package_identity() -> bool {
    use windows::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
    use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    let mut length = 0u32;
    let status = unsafe { GetCurrentPackageFullName(&mut length, None) };
    status != APPMODEL_ERROR_NO_PACKAGE && length > 0
}

fn postprocess_recognized_text(language: &str, text: &str) -> String {
    if language != "ar" {
        return text.to_owned();
    }

    text.lines()
        .map(|line| {
            let bidi = unicode_bidi::BidiInfo::new(line, None);
            bidi.paragraphs
                .first()
                .map(|paragraph| {
                    bidi.reorder_line(paragraph, paragraph.range.clone())
                        .into_owned()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::postprocess_recognized_text;

    #[test]
    fn arabic_visual_order_is_restored_per_line() {
        assert_eq!(
            postprocess_recognized_text("ar", "ةمجرت\nةشاشلا"),
            "ترجمة\nالشاشة"
        );
    }

    #[test]
    fn non_arabic_text_is_not_reordered() {
        assert_eq!(postprocess_recognized_text("ru", "Перевод"), "Перевод");
    }
}
