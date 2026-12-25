//! Reading and writing the settings document.
//!
//! One typed shape, a schema version, and a reader that takes the document
//! field by field so a single unusable value cannot reset every other
//! preference. Kept apart from the interface it configures: this is a file
//! format, and it changes for different reasons than a window does.

use std::{
    error::Error,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rust_protocol::{
    DictationLanguage, DictationWord, FillerCleanup, HotkeyBindings, RewriteProviderEntry,
    SpeechOutputMode, TranscriptionProviderEntry, TranslationLanguage, TranslationProviderEntry,
    TranslationTier,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{
    AppState, BroadcastMicPalette, CircularSpectrumPalette, DEFAULT_TRANSLATION_BLUR_RADIUS,
    MAX_TRANSLATION_BLUR_RADIUS, TextActionMode, TranslationDelivery, VisualizerStyle,
    WritingSlateSurface, flow_sphere, localization::UiLocale, pulse_matrix,
    speech_backend::SpeechBackendPreference,
};

pub(crate) fn data_root() -> PathBuf {
    rust_app_core::product::data_root()
}

fn settings_path() -> PathBuf {
    data_root().join("settings.json")
}

#[derive(Debug, Clone)]
pub(crate) struct SettingsStorage {
    primary: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoadedSettings {
    pub(crate) settings: SavedSettings,
    pub(crate) needs_first_run_choice: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirstRunChoice {
    pub(crate) download_recommended_speech_model: bool,
    /// The catalog model recommended for this computer's hardware.
    pub(crate) speech_model_id: &'static str,
}

impl SettingsStorage {
    pub(crate) fn new(primary: PathBuf) -> Self {
        Self { primary }
    }

    fn temporary(&self) -> PathBuf {
        self.primary.with_extension("tmp")
    }

    fn previous(&self) -> PathBuf {
        self.primary.with_extension("previous")
    }

    fn installer_language_temporary(&self) -> PathBuf {
        self.primary.with_extension("installer-language.tmp")
    }

    #[cfg(feature = "screen-translation")]
    fn screenshot_retention_temporary(&self) -> PathBuf {
        self.primary.with_extension("screenshot-retention.tmp")
    }

    /// Reads the newest valid candidate left by either a completed or an
    /// interrupted replacement. Invalid candidates are retained under a
    /// diagnostic name instead of being silently overwritten.
    #[cfg(test)]
    pub(crate) fn load_recovering(&self) -> SavedSettings {
        self.load_recovering_with_origin().settings
    }

    #[cfg(test)]
    pub(crate) fn load_recovering_with_origin(&self) -> LoadedSettings {
        self.load_recovering_with_installer_language(None)
    }

    #[cfg(test)]
    pub(crate) fn load_recovering_with_installer_locale(
        &self,
        installer_locale: Option<UiLocale>,
    ) -> LoadedSettings {
        let language = installer_locale.map(crate::installer_locale::InstallerLanguage::Legacy);
        self.load_recovering_with_installer_language(language.as_ref())
    }

    pub(crate) fn load_recovering_with_installer_language(
        &self,
        language: Option<&crate::installer_locale::InstallerLanguage>,
    ) -> LoadedSettings {
        let previous = self.previous();
        let temporary = self.temporary();
        let installer_temporary = self.installer_language_temporary();
        let diagnostic_directory = self
            .primary
            .parent()
            .filter(|path| is_plain_settings_directory(path));
        if let Some(directory) = diagnostic_directory {
            Self::scrub_quarantined_companion_settings(
                directory,
                [&self.primary, &previous, &temporary],
            );
        }
        let mut candidates = [&self.primary, &previous, &temporary, &installer_temporary]
            .into_iter()
            .filter_map(|path| {
                let bytes = fs::read(path).ok()?;
                let modified = fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(UNIX_EPOCH);
                Some((path.to_path_buf(), bytes, modified))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, _, modified)| std::cmp::Reverse(*modified));
        let mut invalid = Vec::new();
        let mut valid = Vec::new();
        for (path, bytes, modified) in candidates {
            // Recovery uses the ordinary settings files. Keep installer failures for diagnosis.
            let participates_in_recovery = path != installer_temporary;
            let (settings, migrated) = match parse_settings_checked(&bytes) {
                Ok((settings, migrated)) => (Some(settings), migrated),
                Err(error) if participates_in_recovery => {
                    if diagnostic_directory.is_some() && (error.is_eof() || bytes.ends_with(b"-")) {
                        Self::scrub_companion_from_diagnostic(&path);
                    }
                    invalid.push((path, error));
                    continue;
                }
                Err(error) if error.is_eof() || bytes.ends_with(b"-") => (
                    None,
                    scrub_companion_settings_diagnostic(&bytes, error.is_eof()),
                ),
                Err(_) => continue,
            };
            let (bytes, materialized) = if let Some(migrated) = migrated {
                let result = Self::replace_migrated_candidate(&path, &migrated, modified);
                if let Err(error) = &result {
                    rust_app_core::diagnostics::log_line(&format!(
                        "settings migration=visualizer source={} retry=pending error={error}",
                        path.display()
                    ));
                }
                (migrated, result.is_ok())
            } else {
                (bytes, true)
            };
            if let Some(settings) = settings.filter(|_| participates_in_recovery) {
                valid.push((path, bytes, materialized, settings));
            }
        }
        for (path, error) in invalid {
            self.quarantine(&path, &error);
        }

        let Some((source, bytes, materialized, mut settings)) = valid.into_iter().next() else {
            let mut settings = SavedSettings::default();
            if let Some(language) = language {
                settings.ui_locale = language.locale();
                if let crate::installer_locale::InstallerLanguage::Request {
                    installation_id, ..
                } = language
                {
                    settings.applied_installer_language_id = Some(installation_id.clone());
                }
            }
            // No profile is written until the user confirms the first-run
            // choice. A cancelled prompt sees this durable request again.
            return LoadedSettings {
                settings,
                needs_first_run_choice: true,
            };
        };
        if source != self.primary {
            let restored = if source == temporary {
                if materialized {
                    // Reopening the recovery file could truncate the only copy.
                    rust_platform_windows::replace_file_atomically(
                        &self.primary,
                        &source,
                        &previous,
                    )
                } else {
                    // Preserve the original recovery candidate for another migration attempt.
                    Err(io::Error::other("the recovered file could not be migrated"))
                }
            } else {
                self.replace_bytes_atomically(&bytes)
            };
            if let Err(error) = restored {
                rust_app_core::diagnostics::log_line(&format!(
                    "settings recovery=loaded source={} reinstall=failed error={error}",
                    source.display()
                ));
            }
        }
        if let Some(crate::installer_locale::InstallerLanguage::Request {
            locale,
            installation_id,
        }) = language
            && settings.applied_installer_language_id.as_deref() != Some(installation_id.as_str())
        {
            settings.ui_locale = *locale;
            let mut requested = settings.clone();
            requested.applied_installer_language_id = Some(installation_id.clone());
            match self.replace_installer_language_atomically(&requested) {
                Ok(()) => {
                    settings = requested;
                    rust_app_core::diagnostics::log_line(&format!(
                        "installer_language result=applied locale={} installation_id={installation_id}",
                        locale.code()
                    ));
                }
                Err(error) => rust_app_core::diagnostics::log_line(&format!(
                    "installer_language result=save_failed locale={} installation_id={installation_id} retry=pending error={error}",
                    locale.code()
                )),
            }
        }
        LoadedSettings {
            settings,
            needs_first_run_choice: false,
        }
    }

    pub(crate) fn replace_atomically(&self, settings: &SavedSettings) -> io::Result<()> {
        let bytes = self.bytes_for_save(settings)?;
        self.replace_bytes_atomically(&bytes)
    }

    /// Keep preferences from newer builds when an automatic or user-initiated
    /// save writes this build's known fields back to the current profile.
    fn bytes_for_save(&self, settings: &SavedSettings) -> io::Result<Vec<u8>> {
        let Value::Object(mut document) =
            serde_json::to_value(settings).map_err(io::Error::other)?
        else {
            return Err(io::Error::other("settings must serialize as an object"));
        };
        match fs::read(&self.primary) {
            Ok(bytes) => {
                if let Ok(previous) = serde_json::from_slice::<Map<String, Value>>(&bytes) {
                    for (key, value) in previous {
                        if key != RETIRED_COMPANION_POSITION {
                            document.entry(key).or_insert(value);
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        serde_json::to_vec_pretty(&document).map_err(io::Error::other)
    }

    fn replace_bytes_atomically(&self, bytes: &[u8]) -> io::Result<()> {
        self.replace_bytes_using_temporary(bytes, &self.temporary())
    }

    fn scrub_quarantined_companion_settings(directory: &Path, sources: [&Path; 3]) {
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some((source, stamp)) =
                name.to_str().and_then(|name| name.rsplit_once(".corrupt-"))
            else {
                continue;
            };
            if !stamp.is_empty()
                && stamp.bytes().all(|byte| byte.is_ascii_digit())
                && sources
                    .iter()
                    .any(|path| path.file_name() == Some(std::ffi::OsStr::new(source)))
            {
                Self::scrub_companion_from_diagnostic(&entry.path());
            }
        }
    }

    fn scrub_companion_from_diagnostic(path: &Path) {
        let result = (|| -> io::Result<()> {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_file() || is_settings_reparse_point(&metadata) {
                return Ok(());
            }
            let mut options = File::options();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let mut file = options.open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || is_settings_reparse_point(&metadata) {
                return Ok(());
            }

            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            drop(file);
            let known_boundary = match serde_json::from_slice::<Map<String, Value>>(&bytes) {
                Ok(_) => true,
                Err(error) if error.is_eof() => true,
                Err(_) if bytes.ends_with(b"-") => false,
                Err(_) => return Ok(()),
            };
            if let Some(migrated) = scrub_companion_settings_diagnostic(&bytes, known_boundary) {
                Self::replace_migrated_candidate(path, &migrated, metadata.modified()?)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            rust_app_core::diagnostics::log_line(&format!(
                "settings migration=visualizer source={} retry=pending error={error}",
                path.display()
            ));
        }
    }

    /// Update each candidate in place, preserving its priority on the next
    /// startup. A normal settings save would rotate the primary over a backup.
    fn replace_migrated_candidate(
        path: &Path,
        bytes: &[u8],
        modified: SystemTime,
    ) -> io::Result<()> {
        if !path.parent().is_some_and(is_plain_settings_directory) {
            return Err(io::Error::other(
                "settings migration directory contains a reparse point",
            ));
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() || is_settings_reparse_point(&metadata) {
            return Err(io::Error::other(
                "settings migration target is not a regular file",
            ));
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let replacement = path.with_extension(format!(
            "visualizer-migration-{}-{stamp}.tmp",
            std::process::id()
        ));
        let mut file = File::create_new(&replacement)?;
        let written = file
            .write_all(bytes)
            .and_then(|()| file.set_modified(modified))
            .and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&replacement, path));
        if result.is_err() {
            let _ = fs::remove_file(replacement);
        }
        result
    }

    fn replace_installer_language_atomically(&self, settings: &SavedSettings) -> io::Result<()> {
        let bytes = self.bytes_for_save(settings)?;
        // A failed request must not look consumed when ordinary startup
        // recovery inspects .tmp. Retain its separate temporary for diagnosis;
        // only the atomic primary replacement consumes locale and ID together.
        self.replace_bytes_using_temporary(&bytes, &self.installer_language_temporary())
    }

    #[cfg(feature = "screen-translation")]
    fn replace_screenshot_retention_atomically(&self, settings: &SavedSettings) -> io::Result<()> {
        let bytes = self.bytes_for_save(settings)?;
        // An opt-in that failed to replace the primary must not take effect
        // when startup recovers ordinary settings.
        self.replace_bytes_using_temporary(&bytes, &self.screenshot_retention_temporary())
    }

    fn replace_bytes_using_temporary(&self, bytes: &[u8], temporary: &Path) -> io::Result<()> {
        if let Some(parent) = self.primary.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = File::create(temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);

        let previous = self.previous();
        // A failed ordinary .tmp remains available for startup recovery; a
        // failed installer request uses its separate, ignored temporary.
        // ReplaceFileW replaces an existing backup as part of the same
        // operation; deleting it first would create a window
        // in which a failed replacement had also destroyed the last known-good
        // document.
        rust_platform_windows::replace_file_atomically(&self.primary, temporary, &previous)?;
        Ok(())
    }

    fn quarantine(&self, path: &Path, error: &serde_json::Error) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis());
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("settings");
        let diagnostic = path.with_file_name(format!("{name}.corrupt-{stamp}"));
        match fs::rename(path, &diagnostic) {
            Ok(()) => rust_app_core::diagnostics::log_line(&format!(
                "settings result=unreadable source={} retained={} error={error}",
                path.display(),
                diagnostic.display()
            )),
            Err(rename_error) => rust_app_core::diagnostics::log_line(&format!(
                "settings result=unreadable source={} retain=failed error={error}; rename_error={rename_error}",
                path.display()
            )),
        }
    }
}

/// Version of the on-disk settings document.
///
/// Bump this when a field changes meaning, not when one is added: unknown
/// fields are ignored on read and missing fields fall back to their default,
/// so pure additions stay compatible in both directions.
pub(crate) const SETTINGS_SCHEMA_VERSION: u32 = 1;
const DEFAULT_VISUALIZER_STYLE: VisualizerStyle = VisualizerStyle::FlowSphere;
const RETIRED_COMPANION_POSITION: &str = "companion_home_position";
pub(crate) const DEFAULT_SCREENSHOT_RETENTION_HOURS: u32 = 24;
pub(crate) const DEFAULT_SCREENSHOT_RETENTION_BYTES: u64 = 500 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SavedSettings {
    pub(crate) schema_version: u32,
    pub(crate) ui_locale: UiLocale,
    pub(crate) applied_installer_language_id: Option<String>,
    pub(crate) selected_model_id: Option<String>,
    pub(crate) speech_backend_preference: SpeechBackendPreference,
    pub(crate) output_mode: SpeechOutputMode,
    pub(crate) dictation_language: DictationLanguage,
    pub(crate) fast_release_previews: bool,
    pub(crate) avoid_clipboard_insertion: bool,
    pub(crate) tap_to_record: bool,
    /// Words the user taught the dictation, newest first.
    pub(crate) dictation_words: Vec<DictationWord>,
    pub(crate) filler_cleanup: FillerCleanup,
    pub(crate) check_for_updates: bool,
    pub(crate) visualizer_style: VisualizerStyle,
    pub(crate) circular_spectrum_palette: CircularSpectrumPalette,
    pub(crate) broadcast_mic_palette: BroadcastMicPalette,
    pub(crate) flow_sphere_palette: flow_sphere::FlowSpherePalette,
    pub(crate) pulse_matrix_palette: pulse_matrix::PulseMatrixPalette,
    pub(crate) writing_slate_surface: WritingSlateSurface,
    pub(crate) selected_translation_tier: Option<TranslationTier>,
    pub(crate) selected_translation_model_id: Option<String>,
    pub(crate) translation_enabled: bool,
    pub(crate) layout_enabled: bool,
    pub(crate) translation_keep_warm: bool,
    pub(crate) translation_blur_radius: u32,
    pub(crate) translation_primary_language: TranslationLanguage,
    pub(crate) translation_secondary_language: TranslationLanguage,
    pub(crate) selection_english_to_russian: bool,
    pub(crate) screen_translation_target_language: Option<TranslationLanguage>,
    pub(crate) text_action_mode: TextActionMode,
    pub(crate) translation_delivery: TranslationDelivery,
    pub(crate) history_enabled: bool,
    pub(crate) screenshot_retention_enabled: bool,
    pub(crate) screenshot_retention_hours: u32,
    pub(crate) screenshot_retention_max_bytes: u64,
    pub(crate) hotkeys: HotkeyBindings,
    /// The user's ordered transcription list. Empty means "never configured",
    /// and the worker keeps its own default of the local engine first.
    pub(crate) transcription_providers: Vec<TranscriptionProviderEntry>,
    pub(crate) translation_providers: Vec<TranslationProviderEntry>,
    /// The services and the local model that rewrite text.
    pub(crate) rewrite_providers: Vec<RewriteProviderEntry>,
}

impl Default for SavedSettings {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            ui_locale: UiLocale::System,
            applied_installer_language_id: None,
            selected_model_id: None,
            speech_backend_preference: SpeechBackendPreference::default(),
            output_mode: SpeechOutputMode::default(),
            dictation_language: DictationLanguage::default(),
            fast_release_previews: true,
            avoid_clipboard_insertion: false,
            tap_to_record: true,
            dictation_words: Vec::new(),
            filler_cleanup: FillerCleanup::default(),
            check_for_updates: true,
            visualizer_style: DEFAULT_VISUALIZER_STYLE,
            circular_spectrum_palette: CircularSpectrumPalette::default(),
            broadcast_mic_palette: BroadcastMicPalette::default(),
            flow_sphere_palette: flow_sphere::FlowSpherePalette::BlackYellow,
            pulse_matrix_palette: pulse_matrix::PulseMatrixPalette::default(),
            writing_slate_surface: WritingSlateSurface::default(),
            selected_translation_tier: None,
            selected_translation_model_id: None,
            translation_enabled: false,
            layout_enabled: true,
            translation_keep_warm: true,
            translation_blur_radius: DEFAULT_TRANSLATION_BLUR_RADIUS,
            translation_primary_language: TranslationLanguage::English,
            translation_secondary_language: TranslationLanguage::Russian,
            selection_english_to_russian: false,
            screen_translation_target_language: None,
            text_action_mode: TextActionMode::default(),
            translation_delivery: TranslationDelivery::default(),
            history_enabled: true,
            screenshot_retention_enabled: false,
            screenshot_retention_hours: DEFAULT_SCREENSHOT_RETENTION_HOURS,
            screenshot_retention_max_bytes: DEFAULT_SCREENSHOT_RETENTION_BYTES,
            hotkeys: HotkeyBindings::default(),
            transcription_providers: Vec::new(),
            translation_providers: Vec::new(),
            rewrite_providers: Vec::new(),
        }
    }
}

/// Reads settings field by field so one unusable value costs only that field.
///
/// A derived `Deserialize` would reject the whole document over a single
/// renamed enum variant or hand-edited value, silently resetting every other
/// preference. Unknown fields are ignored, which is what makes a document
/// written by a newer build readable by an older one.
impl SavedSettings {
    fn from_document(document: Map<String, Value>) -> Self {
        fn read<T: DeserializeOwned>(
            document: &serde_json::Map<String, serde_json::Value>,
            key: &str,
            slot: &mut T,
        ) {
            if let Some(value) = document.get(key)
                && let Ok(parsed) = T::deserialize(value.clone())
            {
                *slot = parsed;
            }
        }

        let mut settings = Self::default();
        read(&document, "schema_version", &mut settings.schema_version);
        read(&document, "ui_locale", &mut settings.ui_locale);
        read(
            &document,
            "applied_installer_language_id",
            &mut settings.applied_installer_language_id,
        );
        read(
            &document,
            "selected_model_id",
            &mut settings.selected_model_id,
        );
        read(
            &document,
            "speech_backend_preference",
            &mut settings.speech_backend_preference,
        );
        read(&document, "output_mode", &mut settings.output_mode);
        read(
            &document,
            "dictation_language",
            &mut settings.dictation_language,
        );
        read(
            &document,
            "fast_release_previews",
            &mut settings.fast_release_previews,
        );
        read(
            &document,
            "avoid_clipboard_insertion",
            &mut settings.avoid_clipboard_insertion,
        );
        read(&document, "tap_to_record", &mut settings.tap_to_record);
        read(&document, "dictation_words", &mut settings.dictation_words);
        settings.dictation_words =
            rust_app_core::dictation_words::normalized_list(&settings.dictation_words);
        read(&document, "filler_cleanup", &mut settings.filler_cleanup);
        read(
            &document,
            "check_for_updates",
            &mut settings.check_for_updates,
        );
        read(
            &document,
            "visualizer_style",
            &mut settings.visualizer_style,
        );
        settings.visualizer_style = settings.visualizer_style.released_or_default();
        read(
            &document,
            "circular_spectrum_palette",
            &mut settings.circular_spectrum_palette,
        );
        read(
            &document,
            "broadcast_mic_palette",
            &mut settings.broadcast_mic_palette,
        );
        read(
            &document,
            "flow_sphere_palette",
            &mut settings.flow_sphere_palette,
        );
        read(
            &document,
            "pulse_matrix_palette",
            &mut settings.pulse_matrix_palette,
        );
        read(
            &document,
            "writing_slate_surface",
            &mut settings.writing_slate_surface,
        );
        read(
            &document,
            "selected_translation_tier",
            &mut settings.selected_translation_tier,
        );
        read(
            &document,
            "selected_translation_model_id",
            &mut settings.selected_translation_model_id,
        );
        read(
            &document,
            "translation_enabled",
            &mut settings.translation_enabled,
        );
        read(&document, "layout_enabled", &mut settings.layout_enabled);
        read(
            &document,
            "translation_keep_warm",
            &mut settings.translation_keep_warm,
        );
        read(
            &document,
            "translation_blur_radius",
            &mut settings.translation_blur_radius,
        );
        read(
            &document,
            "translation_primary_language",
            &mut settings.translation_primary_language,
        );
        read(
            &document,
            "translation_secondary_language",
            &mut settings.translation_secondary_language,
        );
        read(
            &document,
            "selection_english_to_russian",
            &mut settings.selection_english_to_russian,
        );
        read(
            &document,
            "screen_translation_target_language",
            &mut settings.screen_translation_target_language,
        );
        read(
            &document,
            "text_action_mode",
            &mut settings.text_action_mode,
        );
        read(
            &document,
            "translation_delivery",
            &mut settings.translation_delivery,
        );
        read(&document, "history_enabled", &mut settings.history_enabled);
        read(
            &document,
            "screenshot_retention_enabled",
            &mut settings.screenshot_retention_enabled,
        );
        read(
            &document,
            "screenshot_retention_hours",
            &mut settings.screenshot_retention_hours,
        );
        read(
            &document,
            "screenshot_retention_max_bytes",
            &mut settings.screenshot_retention_max_bytes,
        );
        let has_hotkeys = document.contains_key("hotkeys");
        read(&document, "hotkeys", &mut settings.hotkeys);
        if !has_hotkeys {
            settings.hotkeys.correct_layout.enabled = settings.layout_enabled;
            settings.hotkeys.translate.enabled = settings.translation_enabled;
        }
        read(
            &document,
            "transcription_providers",
            &mut settings.transcription_providers,
        );
        read(
            &document,
            "translation_providers",
            &mut settings.translation_providers,
        );
        read(
            &document,
            "rewrite_providers",
            &mut settings.rewrite_providers,
        );
        settings
    }
}

impl SavedSettings {
    pub(crate) fn from_state(state: &AppState) -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            ui_locale: state.ui_locale,
            applied_installer_language_id: state.applied_installer_language_id.clone(),
            selected_model_id: Some(state.selected_model_id.clone()),
            speech_backend_preference: state.speech_backend_preference,
            output_mode: state.output_mode,
            dictation_language: state.dictation_language,
            fast_release_previews: state.fast_release_previews,
            avoid_clipboard_insertion: state.avoid_clipboard_insertion,
            tap_to_record: state.tap_to_record,
            dictation_words: state.dictation_words.clone(),
            filler_cleanup: state.filler_cleanup,
            check_for_updates: state.check_for_updates,
            visualizer_style: state.visualizer_style,
            circular_spectrum_palette: state.circular_spectrum_palette,
            broadcast_mic_palette: state.broadcast_mic_palette,
            flow_sphere_palette: state.flow_sphere_palette,
            pulse_matrix_palette: state.pulse_matrix_palette,
            writing_slate_surface: state.writing_slate_surface,
            selected_translation_tier: state.selected_translation_tier,
            selected_translation_model_id: state.selected_translation_model_id.clone(),
            translation_enabled: state.translation_enabled,
            layout_enabled: state.layout_enabled,
            translation_keep_warm: state.translation_keep_warm,
            translation_blur_radius: state.translation_blur_radius,
            translation_primary_language: state.translation_primary_language,
            translation_secondary_language: state.translation_secondary_language,
            selection_english_to_russian: state.selection_english_to_russian,
            screen_translation_target_language: state.screen_translation_target_language,
            text_action_mode: state.text_action_mode,
            translation_delivery: state.translation_delivery,
            history_enabled: state.history_enabled,
            screenshot_retention_enabled: state.screenshot_retention_enabled,
            screenshot_retention_hours: state.screenshot_retention_hours,
            screenshot_retention_max_bytes: state.screenshot_retention_max_bytes,
            hotkeys: state.hotkeys.clone(),
            transcription_providers: state.transcription_chain.clone(),
            translation_providers: state.translation_chain.clone(),
            rewrite_providers: state.rewrite_chain.clone(),
        }
    }

    /// Brings a document read from disk into the range the application can
    /// apply. A value outside it comes from a hand edit or an older build, and
    /// is not a reason to refuse to start.
    fn sanitized(mut self) -> Self {
        self.applied_installer_language_id = self
            .applied_installer_language_id
            .filter(|id| crate::installer_locale::valid_installation_id(id))
            .map(|id| id.to_ascii_lowercase());
        self.translation_blur_radius = self
            .translation_blur_radius
            .min(MAX_TRANSLATION_BLUR_RADIUS);
        self.screenshot_retention_hours = self.screenshot_retention_hours.max(1);
        self.screenshot_retention_max_bytes = self.screenshot_retention_max_bytes.max(1);
        self.selected_model_id = self
            .selected_model_id
            .filter(|identifier| !identifier.trim().is_empty());
        if self.translation_primary_language == self.translation_secondary_language {
            self.translation_secondary_language =
                partner_language(self.translation_primary_language);
        }
        // Repair only what the validator rejects. Builds up to 0.8.9 saved the
        // set Windows accepted, so a refused Ctrl+Alt+P was stored as a
        // disabled pause; resetting the whole table for that discarded every
        // other custom chord on each start.
        self.hotkeys = rust_app_core::hotkeys::repair(&self.hotkeys);
        self.schema_version = SETTINGS_SCHEMA_VERSION;
        self
    }
}

/// Reads a settings document. Unknown fields are ignored, missing fields take
/// their default, and an unreadable document falls back to defaults rather
/// than blocking startup.
#[cfg(test)]
pub(crate) fn parse_settings(bytes: &[u8]) -> SavedSettings {
    match parse_settings_checked(bytes) {
        Ok((settings, _)) => settings,
        Err(error) => {
            rust_app_core::diagnostics::log_line(&format!(
                "settings result=unreadable error={error} recovery=defaults"
            ));
            SavedSettings::default()
        }
    }
}

fn parse_settings_checked(
    bytes: &[u8],
) -> Result<(SavedSettings, Option<Vec<u8>>), serde_json::Error> {
    let mut document: Map<String, Value> = serde_json::from_slice(bytes)?;
    let retired_position = document.remove(RETIRED_COMPANION_POSITION).is_some();
    let retired_style =
        document.get("visualizer_style").and_then(Value::as_str) == Some("companion_orb");
    if retired_style {
        document.insert(
            "visualizer_style".into(),
            serde_json::to_value(DEFAULT_VISUALIZER_STYLE)?,
        );
    }
    // Patch only the retired fields. A typed round trip would also change
    // unrelated values and discard preferences introduced by a newer build.
    let migrated = if retired_style || retired_position {
        Some(serde_json::to_vec_pretty(&document)?)
    } else {
        None
    };
    Ok((SavedSettings::from_document(document).sanitized(), migrated))
}

fn is_plain_settings_directory(directory: &Path) -> bool {
    let components = directory.ancestors().collect::<Vec<_>>();
    components
        .iter()
        .rev()
        .filter(|path| !path.as_os_str().is_empty())
        .all(|path| {
            fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.is_dir() && !is_settings_reparse_point(&metadata))
        })
}

fn is_settings_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

// A settings writer can leave a JSON prefix if its write is interrupted.
// Follow proven top-level fields and keep the rest of the diagnostic as written.
fn scrub_companion_settings_diagnostic(bytes: &[u8], mut ended_at_eof: bool) -> Option<Vec<u8>> {
    let skip_whitespace = |offset: usize| {
        offset
            + bytes[offset..]
                .iter()
                .take_while(|&&byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                .count()
    };
    let object_start = skip_whitespace(0);
    if bytes.get(object_start) != Some(&b'{') {
        return None;
    }

    let default_style = serde_json::to_vec(&DEFAULT_VISUALIZER_STYLE).ok()?;
    let mut field_start = object_start + 1;
    let mut previous_comma = None;
    let mut migrated = Vec::new();
    let mut copied = 0;

    loop {
        let key_start = skip_whitespace(field_start);
        let mut keys =
            serde_json::Deserializer::from_slice(&bytes[key_start..]).into_iter::<String>();
        let Some(Ok(key)) = keys.next() else {
            break;
        };
        let colon = skip_whitespace(key_start + keys.byte_offset());
        if bytes.get(colon) != Some(&b':') {
            break;
        }

        let value_start = skip_whitespace(colon + 1);
        let mut values =
            serde_json::Deserializer::from_slice(&bytes[value_start..]).into_iter::<Value>();
        let (value_end, complete) = match values.next() {
            Some(Ok(_)) => (value_start + values.byte_offset(), true),
            Some(Err(error))
                if error.is_eof() || key == RETIRED_COMPANION_POSITION && bytes.ends_with(b"-") =>
            {
                (bytes.len(), false)
            }
            None => (bytes.len(), false),
            _ => break,
        };
        let next = skip_whitespace(value_end);
        let delimiter = bytes.get(next).copied();
        if !matches!(delimiter, Some(b',' | b'}') | None) {
            break;
        }

        let value = &bytes[value_start..value_end];
        let edit = match key.as_str() {
            "visualizer_style" if value == br#""companion_orb""# => {
                Some((value_start, value_end, default_style.as_slice()))
            }
            RETIRED_COMPANION_POSITION if is_legacy_companion_position(value, complete) => {
                // Serde reports a number cut after its minus sign as a syntax error.
                ended_at_eof |= !complete && value.ends_with(b"-");
                let (start, end) = if delimiter == Some(b',') {
                    (field_start, next + 1)
                } else {
                    (previous_comma.unwrap_or(field_start).max(copied), value_end)
                };
                Some((start, end, &[][..]))
            }
            _ => None,
        };
        if let Some((start, end, replacement)) = edit {
            migrated.extend_from_slice(&bytes[copied..start]);
            migrated.extend_from_slice(replacement);
            copied = end;
        }
        if delimiter != Some(b',') {
            break;
        }
        previous_comma = Some(next);
        field_start = next + 1;
    }

    if !ended_at_eof || copied == 0 {
        return None;
    }
    migrated.extend_from_slice(&bytes[copied..]);
    Some(migrated)
}

fn is_legacy_companion_position(value: &[u8], complete: bool) -> bool {
    if complete {
        return serde_json::from_slice::<Option<(i32, i32)>>(value).is_ok();
    }
    if b"null".starts_with(value) {
        return true;
    }
    if value.first() != Some(&b'[') {
        return false;
    }

    // A cut inside either integer can end with its last digit or a minus sign.
    // Try the missing tuple components in memory to identify the old format.
    [b"]".as_slice(), b"1]", b",0]", b"1,0]"]
        .into_iter()
        .any(|suffix| serde_json::from_reader::<_, (i32, i32)>(value.chain(suffix)).is_ok())
}

pub(crate) fn load_settings() -> LoadedSettings {
    SettingsStorage::new(settings_path())
        .load_recovering_with_installer_language(crate::installer_locale::load().as_ref())
}

const TRANSCRIPTION_PROVIDER_IDS: [&str; 6] =
    ["local", "groq", "cloudflare", "azure", "deepgram", "custom"];

/// The translation pair for a new installation, from the languages this
/// Windows user has set up (display languages, then keyboard layouts). Foreign
/// text is translated into the first; text in the first goes to the second.
/// Nothing assumes Russian or English: the user changes either in Settings.
pub(crate) fn system_translation_pair(
    codes: &[String],
) -> (TranslationLanguage, TranslationLanguage) {
    let mut languages = Vec::new();
    for language in codes
        .iter()
        .filter_map(|code| TranslationLanguage::from_code(code))
    {
        if !languages.contains(&language) {
            languages.push(language);
        }
    }
    let primary = languages
        .first()
        .copied()
        .unwrap_or(TranslationLanguage::English);
    let secondary = languages
        .iter()
        .copied()
        .find(|language| *language != primary)
        .unwrap_or_else(|| partner_language(primary));
    (primary, secondary)
}

/// A second language when the user has set up only one: English, or for an
/// English-only user the most widely learned other language.
fn partner_language(language: TranslationLanguage) -> TranslationLanguage {
    if language == TranslationLanguage::English {
        TranslationLanguage::Spanish
    } else {
        TranslationLanguage::English
    }
}

pub(crate) fn apply_first_run_choice(
    mut settings: SavedSettings,
    choice: FirstRunChoice,
) -> SavedSettings {
    let (primary, secondary) =
        system_translation_pair(&rust_platform_windows::user_language_codes());
    settings.translation_primary_language = primary;
    settings.translation_secondary_language = secondary;
    settings.selected_model_id = Some(choice.speech_model_id.to_owned());
    settings.transcription_providers = TRANSCRIPTION_PROVIDER_IDS
        .into_iter()
        .map(|id| TranscriptionProviderEntry {
            id: id.to_owned(),
            enabled: id == "local" && choice.download_recommended_speech_model,
            endpoint: None,
            model: None,
            account: None,
        })
        .collect();
    settings
}

pub(crate) fn save_first_run_settings(settings: &SavedSettings) -> Result<(), Box<dyn Error>> {
    SettingsStorage::new(settings_path()).replace_atomically(settings)?;
    Ok(())
}

pub(crate) fn save_settings(state: &AppState) -> Result<(), Box<dyn Error>> {
    SettingsStorage::new(settings_path())
        .replace_atomically(&SavedSettings::from_state(state))
        .inspect_err(report_settings_save_failure)?;
    Ok(())
}

#[cfg(feature = "screen-translation")]
pub(crate) fn save_screenshot_retention(state: &AppState, enabled: bool) -> io::Result<()> {
    let settings = SavedSettings {
        screenshot_retention_enabled: enabled,
        ..SavedSettings::from_state(state)
    };
    SettingsStorage::new(settings_path())
        .replace_screenshot_retention_atomically(&settings)
        .inspect_err(report_settings_save_failure)
}

fn report_settings_save_failure(error: &io::Error) {
    rust_app_core::diagnostics::log_line(&format!("settings save=failed error={error}"));
    crate::dispatch_runtime_event(crate::RuntimeEvent::SettingsSaveFailed);
}

#[cfg(test)]
mod settings_document_tests {
    use std::{fs, thread, time::Duration};

    use rust_protocol::{
        DictationLanguage, HotkeyAction, HotkeyBindings, HotkeySpec, SpeechOutputMode,
        TranslationLanguage, TranslationTier,
    };

    use crate::{pulse_matrix::PulseMatrixPalette, speech_backend::SpeechBackend};
    use tempfile::tempdir;

    use super::{
        AppState, BroadcastMicPalette, DEFAULT_SCREENSHOT_RETENTION_BYTES,
        DEFAULT_SCREENSHOT_RETENTION_HOURS, FirstRunChoice, MAX_TRANSLATION_BLUR_RADIUS,
        SETTINGS_SCHEMA_VERSION, SavedSettings, SettingsStorage, TextActionMode, VisualizerStyle,
        apply_first_run_choice, parse_settings,
    };

    /// Exactly what the 0.5.27 build wrote, before the document carried a
    /// schema version.
    const PREVIOUS_DOCUMENT: &[u8] = br#"{
      "selected_model_id": "whisper-large-v3-turbo",
      "speech_backend_preference": "auto",
      "output_mode": "original_language",
      "fast_release_previews": true,
      "visualizer_style": "voice_orb",
      "companion_home_position": [120, 240],
      "selected_translation_tier": "tiny",
      "translation_enabled": true,
      "history_enabled": false
    }"#;

    #[test]
    fn a_document_from_the_previous_build_keeps_its_values() {
        let settings = parse_settings(PREVIOUS_DOCUMENT);

        assert_eq!(
            settings.selected_model_id.as_deref(),
            Some("whisper-large-v3-turbo")
        );
        assert_eq!(
            settings.selected_translation_tier,
            Some(TranslationTier::Tiny)
        );
        assert_eq!(settings.selected_translation_model_id, None);
        assert!(settings.translation_enabled);
        assert!(!settings.history_enabled);
    }

    #[test]
    fn a_translation_catalog_id_round_trips_without_replacing_the_legacy_tier() {
        let mut settings = SavedSettings {
            selected_translation_model_id: Some("firefox-de-en-v3".to_owned()),
            selected_translation_tier: Some(TranslationTier::Compact),
            ..SavedSettings::default()
        };
        let encoded = serde_json::to_vec(&settings).unwrap();
        settings = parse_settings(&encoded);

        assert_eq!(
            settings.selected_translation_model_id.as_deref(),
            Some("firefox-de-en-v3")
        );
        assert_eq!(
            settings.selected_translation_tier,
            Some(TranslationTier::Compact)
        );
    }

    #[test]
    fn fields_absent_from_an_older_document_take_their_default() {
        let settings = parse_settings(PREVIOUS_DOCUMENT);
        let defaults = SavedSettings::default();

        // Written by neither the previous build nor this document.
        assert_eq!(settings.layout_enabled, defaults.layout_enabled);
        assert_eq!(
            settings.translation_keep_warm,
            defaults.translation_keep_warm
        );
        assert_eq!(
            settings.translation_blur_radius,
            defaults.translation_blur_radius
        );
        assert_eq!(settings.text_action_mode, defaults.text_action_mode);
        assert_eq!(
            settings.broadcast_mic_palette,
            defaults.broadcast_mic_palette
        );
        assert_eq!(settings.pulse_matrix_palette, defaults.pulse_matrix_palette);
        assert_eq!(
            settings.screenshot_retention_enabled,
            defaults.screenshot_retention_enabled
        );
        assert_eq!(
            settings.screenshot_retention_hours,
            DEFAULT_SCREENSHOT_RETENTION_HOURS
        );
        assert_eq!(
            settings.screenshot_retention_max_bytes,
            DEFAULT_SCREENSHOT_RETENTION_BYTES
        );
        assert_eq!(
            settings.writing_slate_surface,
            defaults.writing_slate_surface
        );
        let mut expected_hotkeys = HotkeyBindings::default();
        expected_hotkeys.correct_layout.enabled = settings.layout_enabled;
        expected_hotkeys.translate.enabled = settings.translation_enabled;
        assert_eq!(settings.hotkeys, expected_hotkeys);
    }

    #[test]
    fn retired_visualizers_migrate_to_the_first_supported_style() {
        assert_eq!(
            SavedSettings::default().visualizer_style,
            VisualizerStyle::FlowSphere
        );
        for retired in ["voice_orb", "symmetric_spectrum", "fluid_ribbon"] {
            let document = format!(r#"{{"visualizer_style":"{retired}"}}"#);
            assert_eq!(
                parse_settings(document.as_bytes()).visualizer_style,
                VisualizerStyle::BroadcastMic,
                "retired style {retired}"
            );
        }
    }

    #[test]
    fn customized_hotkeys_survive_a_settings_round_trip() {
        let mut saved = SavedSettings::default();
        saved.hotkeys.binding_mut(HotkeyAction::Translate).spec =
            HotkeySpec::control_alt(b'G' as u16);
        saved.hotkeys.binding_mut(HotkeyAction::InsertLast).enabled = false;

        let state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &saved,
        );
        let document = serde_json::to_vec_pretty(&SavedSettings::from_state(&state)).unwrap();

        assert_eq!(parse_settings(&document).hotkeys, saved.hotkeys);
    }

    #[test]
    fn a_document_from_a_newer_build_is_read_without_its_unknown_fields() {
        let settings = parse_settings(
            br#"{"history_enabled": false, "a_setting_from_the_future": {"nested": [1, 2]}}"#,
        );

        assert!(!settings.history_enabled);
        assert_eq!(settings.schema_version, SETTINGS_SCHEMA_VERSION);
    }

    #[test]
    fn fixed_screen_target_round_trips_and_older_documents_keep_automatic() {
        assert_eq!(
            parse_settings(b"{}").screen_translation_target_language,
            None
        );
        let settings = parse_settings(br#"{"screen_translation_target_language":"russian"}"#);
        assert_eq!(
            settings.screen_translation_target_language,
            Some(TranslationLanguage::Russian)
        );
        let state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &settings,
        );
        let saved = serde_json::to_vec(&SavedSettings::from_state(&state)).unwrap();
        assert_eq!(
            parse_settings(&saved).screen_translation_target_language,
            settings.screen_translation_target_language
        );
    }

    #[test]
    fn new_translation_languages_survive_a_profile_round_trip() {
        let settings = parse_settings(
            br#"{
                "history_enabled": false,
                "translation_primary_language": "polish",
                "translation_secondary_language": "czech",
                "screen_translation_target_language": "turkish"
            }"#,
        );
        let state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &settings,
        );
        let saved = serde_json::to_vec(&SavedSettings::from_state(&state)).unwrap();
        let recovered = parse_settings(&saved);

        assert!(!recovered.history_enabled);
        assert_eq!(
            recovered.translation_primary_language,
            TranslationLanguage::Polish
        );
        assert_eq!(
            recovered.translation_secondary_language,
            TranslationLanguage::Czech
        );
        assert_eq!(
            recovered.screen_translation_target_language,
            Some(TranslationLanguage::Turkish)
        );
    }

    #[test]
    fn one_unusable_value_does_not_reset_the_other_settings() {
        // "orb" was never a variant name; a renamed enum or a hand edit looks
        // exactly like this.
        let settings = parse_settings(
            br#"{"visualizer_style": "orb", "history_enabled": false, "layout_enabled": false}"#,
        );

        assert_eq!(
            settings.visualizer_style,
            SavedSettings::default().visualizer_style
        );
        assert!(!settings.history_enabled);
        assert!(!settings.layout_enabled);
    }

    #[test]
    fn an_unreadable_document_falls_back_to_defaults_instead_of_failing() {
        assert_eq!(
            parse_settings(b"{ this is not json"),
            SavedSettings::default()
        );
        assert_eq!(parse_settings(b""), SavedSettings::default());
    }

    #[test]
    fn values_outside_the_supported_range_are_brought_back_into_it() {
        let settings = parse_settings(
            br#"{"translation_blur_radius": 4294967295, "selected_model_id": "   "}"#,
        );

        assert_eq!(
            settings.translation_blur_radius,
            MAX_TRANSLATION_BLUR_RADIUS
        );
        assert_eq!(settings.selected_model_id, None);
    }

    #[test]
    fn a_saved_document_reads_back_as_the_same_settings() {
        let saved = SavedSettings {
            translation_enabled: true,
            dictation_language: DictationLanguage::Russian,
            translation_secondary_language: TranslationLanguage::Ukrainian,
            visualizer_style: VisualizerStyle::default(),
            broadcast_mic_palette: BroadcastMicPalette::Red,
            pulse_matrix_palette: PulseMatrixPalette::RedAmber,
            text_action_mode: TextActionMode::default(),
            screenshot_retention_enabled: false,
            screenshot_retention_hours: 48,
            screenshot_retention_max_bytes: 128 * 1024 * 1024,
            ..SavedSettings::default()
        };

        let state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &saved,
        );
        let document = serde_json::to_vec_pretty(&SavedSettings::from_state(&state)).unwrap();

        assert_eq!(parse_settings(&document), SavedSettings::from_state(&state));
    }

    #[test]
    fn equal_translation_languages_are_repaired_without_resetting_the_document() {
        let settings = parse_settings(
            br#"{"translation_primary_language":"ukrainian","translation_secondary_language":"ukrainian","history_enabled":false}"#,
        );

        assert_eq!(
            settings.translation_primary_language,
            TranslationLanguage::Ukrainian
        );
        assert_eq!(
            settings.translation_secondary_language,
            TranslationLanguage::English
        );
        assert!(!settings.history_enabled);
    }

    #[test]
    fn invalid_persisted_hotkeys_are_repaired_as_one_atomic_set() {
        let settings = parse_settings(
            br#"{
                "translation_enabled": true,
                "hotkeys": {
                    "dictate": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":32},"enabled":true},
                    "insert_last": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":86},"enabled":true},
                    "correct_layout": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":75},"enabled":true},
                    "translate": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":86},"enabled":true},
                    "pause_resume": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":80},"enabled":true}
                }
            }"#,
        );

        assert_eq!(
            settings.hotkeys.translate.spec,
            HotkeySpec::control_alt(b'F' as u16)
        );
        assert!(settings.hotkeys.translate.enabled);
    }

    #[test]
    fn a_pause_saved_as_disabled_does_not_reset_the_other_custom_chords() {
        // The shape 0.8.9 wrote after Windows refused Ctrl+Alt+P: pause
        // disabled, everything else the user's own. Loading it used to replace
        // the whole table with defaults on every start.
        let settings = parse_settings(
            br#"{
                "translation_enabled": true,
                "hotkeys": {
                    "dictate": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":68},"enabled":true},
                    "insert_last": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":73},"enabled":true},
                    "correct_layout": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":75},"enabled":false},
                    "translate": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":84},"enabled":true},
                    "screen_translate": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":71},"enabled":true},
                    "pause_resume": {"spec":{"modifiers":{"control":true,"alt":true,"shift":false,"windows":false},"virtual_key":80},"enabled":false}
                }
            }"#,
        );

        assert!(settings.hotkeys.pause_resume.enabled);
        assert_eq!(
            settings.hotkeys.pause_resume.spec,
            HotkeySpec::control_alt(b'P' as u16)
        );
        assert_eq!(
            settings.hotkeys.dictate.spec,
            HotkeySpec::control_alt(b'D' as u16)
        );
        assert_eq!(
            settings.hotkeys.insert_last.spec,
            HotkeySpec::control_alt(b'I' as u16)
        );
        assert!(!settings.hotkeys.correct_layout.enabled);
        assert_eq!(
            settings.hotkeys.translate.spec,
            HotkeySpec::control_alt(b'T' as u16)
        );
    }

    fn history_setting(enabled: bool) -> SavedSettings {
        SavedSettings {
            history_enabled: enabled,
            ..SavedSettings::default()
        }
    }

    #[test]
    fn automatic_saves_keep_unknown_fields_after_profile_migration() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        let extension = serde_json::json!({"enabled": true, "terms": ["example", null]});
        let original = serde_json::json!({
            "visualizer_style": "companion_orb",
            "companion_home_position": [30, 40],
            "history_enabled": true,
            "future_field": extension
        });
        fs::write(&primary, serde_json::to_vec(&original).unwrap()).unwrap();
        let mut settings = storage.load_recovering();
        settings.history_enabled = false;
        storage.replace_atomically(&settings).unwrap();
        let verify = || {
            let document: serde_json::Value =
                serde_json::from_slice(&fs::read(&primary).unwrap()).unwrap();
            assert_eq!(document["future_field"], extension);
            assert_eq!(document["history_enabled"], false);
            assert_eq!(document["visualizer_style"], "flow_sphere");
            assert!(document.get("companion_home_position").is_none());
        };
        verify();
        storage
            .load_recovering_with_installer_language(Some(&russian_installation(INSTALLATION_ONE)));
        verify();
    }

    #[test]
    fn startup_migrates_retired_companion_settings_in_all_recovery_candidates() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        let candidates = [
            (storage.previous(), "off", "backup-model"),
            (storage.temporary(), "pulse_matrix", "interrupted-model"),
            (primary.clone(), "companion_orb", "primary-model"),
        ];
        let mut before = Vec::new();
        for (index, (path, style, model)) in candidates.iter().enumerate() {
            let document = serde_json::json!({
                "selected_model_id": model, "visualizer_style": style,
                "companion_home_position": [-20, 40], "history_enabled": false,
                "future_preference": {"keep": true}
            });
            fs::write(path, serde_json::to_vec(&document).unwrap()).unwrap();
            let timestamp =
                std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index as u64);
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(timestamp)
                .unwrap();
            before.push(document);
        }
        for _ in 0..2 {
            let loaded = storage.load_recovering_with_origin();
            assert!(!loaded.needs_first_run_choice);
            assert_eq!(
                loaded.settings.visualizer_style,
                VisualizerStyle::FlowSphere
            );
            assert_eq!(
                loaded.settings.selected_model_id.as_deref(),
                Some("primary-model")
            );
            assert!(!loaded.settings.history_enabled);
            for ((path, style, _), original) in candidates.iter().zip(&before) {
                let mut expected = original.clone();
                expected
                    .as_object_mut()
                    .unwrap()
                    .remove("companion_home_position");
                if *style == "companion_orb" {
                    expected["visualizer_style"] = serde_json::json!("flow_sphere");
                }
                let persisted: serde_json::Value =
                    serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                assert_eq!(persisted, expected, "{}", path.display());
            }
        }
    }

    #[test]
    fn startup_scrubs_companion_in_installer_language_temporary_without_recovery() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let diagnostic = primary.with_extension("installer-language.tmp");
        let active = serde_json::to_vec(&serde_json::json!({
            "ui_locale": "english",
            "applied_installer_language_id": INSTALLATION_ONE,
            "history_enabled": false
        }))
        .unwrap();
        fs::write(&primary, &active).unwrap();
        let mut expected_diagnostic = serde_json::json!({
            "ui_locale": "russian",
            "applied_installer_language_id": INSTALLATION_TWO,
            "history_enabled": true,
            "visualizer_style": "companion_orb",
            "companion_home_position": [25, 75],
            "future_preference": {"keep": true}
        });
        fs::write(
            &diagnostic,
            serde_json::to_vec(&expected_diagnostic).unwrap(),
        )
        .unwrap();
        for (index, path) in [&primary, &diagnostic].into_iter().enumerate() {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index as u64),
                )
                .unwrap();
        }

        let storage = SettingsStorage::new(primary.clone());
        let loaded = storage.load_recovering_with_origin();
        assert!(!loaded.needs_first_run_choice);
        assert_eq!(
            loaded.settings.ui_locale,
            crate::localization::UiLocale::English
        );
        assert_eq!(
            applied_installation(&loaded.settings).as_deref(),
            Some(INSTALLATION_ONE)
        );
        assert!(!loaded.settings.history_enabled);
        assert_eq!(fs::read(&primary).unwrap(), active);
        expected_diagnostic
            .as_object_mut()
            .unwrap()
            .remove("companion_home_position");
        expected_diagnostic["visualizer_style"] = serde_json::json!("flow_sphere");
        let retained: serde_json::Value =
            serde_json::from_slice(&fs::read(&diagnostic).unwrap()).unwrap();
        assert_eq!(retained, expected_diagnostic);

        let eof_cases: &[(&[u8], &[u8])] = &[
            (
                br#"{"visualizer_style":"companion_orb""#,
                br#"{"visualizer_style":"flow_sphere""#,
            ),
            (
                br#"{
  "unknown": {"visualizer_style":"companion_orb","companion_home_position":[1,2]},
  "note": "companion_orb",
  "visualizer_style": "companion_orb",
  "companion_home_position": [
    -25,
    75
  ],
  "unfinished": ["#,
                br#"{
  "unknown": {"visualizer_style":"companion_orb","companion_home_position":[1,2]},
  "note": "companion_orb",
  "visualizer_style": "flow_sphere",
  "unfinished": ["#,
            ),
            (
                br#"{
  "history_enabled": true,
  "companion_home_position": [
    -25,
    -"#,
                br#"{
  "history_enabled": true"#,
            ),
            (br#"{"companion_home_position":[17"#, b"{"),
        ];
        for &(incomplete, expected) in eof_cases {
            fs::write(&diagnostic, incomplete).unwrap();
            assert_eq!(storage.load_recovering_with_origin(), loaded);
            assert_eq!(fs::read(&primary).unwrap(), active);
            assert_eq!(fs::read(&diagnostic).unwrap(), expected);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }

        let unrecognized: &[&[u8]] = &[
            br#"{"companion_home_position":{"note":"unrecognized shape"#,
            br#"{"visualizer_style":"companion_orb","unfinished": [!-"#,
        ];
        for &original in unrecognized {
            fs::write(&diagnostic, original).unwrap();
            assert_eq!(storage.load_recovering_with_origin(), loaded);
            assert_eq!(fs::read(&diagnostic).unwrap(), original);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn companion_cleanup_scrubs_only_its_fields_in_quarantined_settings() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        let interrupted = storage.temporary();
        let archived = directory.path().join("settings.json.corrupt-1700000000000");
        let unrelated = directory.path().join("settings.tmp.corrupt-manual");
        let original = br#"{
  "note": "leave companion_orb alone here",
  "visualizer_style": "companion_orb",
  "companion_home_position": [3, 5],
  "unfinished": ["#;
        let expected = br#"{
  "note": "leave companion_orb alone here",
  "visualizer_style": "flow_sphere",
  "unfinished": ["#;
        let active = br#"{"history_enabled":false}"#;
        fs::write(&primary, active).unwrap();
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for path in [&interrupted, &archived, &unrelated] {
            fs::write(path, original).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }

        for _ in 0..2 {
            let loaded = storage.load_recovering_with_origin();
            assert!(!loaded.settings.history_enabled);
            assert_eq!(fs::read(&primary).unwrap(), active);
            assert_eq!(fs::read(&unrelated).unwrap(), original);
            assert!(!interrupted.exists());
            let quarantined = fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        return false;
                    };
                    name.strip_prefix("settings.tmp.corrupt-")
                        .is_some_and(|stamp| stamp.bytes().all(|byte| byte.is_ascii_digit()))
                })
                .unwrap();
            for path in [&archived, &quarantined] {
                assert_eq!(fs::read(path).unwrap(), expected);
                assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
            }
        }
    }

    #[test]
    fn a_missing_primary_recovers_the_newest_valid_temporary_candidate() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        fs::write(
            primary.with_extension("previous"),
            serde_json::to_vec(&history_setting(true)).unwrap(),
        )
        .unwrap();
        let temporary = storage.temporary();
        fs::write(
            &temporary,
            serde_json::to_vec(&history_setting(false)).unwrap(),
        )
        .unwrap();
        let recovered_time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_001);
        for (path, modified) in [
            (storage.previous(), recovered_time - Duration::from_secs(1)),
            (temporary, recovered_time),
        ] {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }

        let loaded = storage.load_recovering();

        assert!(!loaded.history_enabled);
        assert_eq!(parse_settings(&fs::read(&primary).unwrap()), loaded);
        assert_eq!(
            fs::metadata(primary).unwrap().modified().unwrap(),
            recovered_time
        );
    }

    #[cfg(feature = "screen-translation")]
    #[test]
    fn an_uncommitted_screen_history_opt_in_does_not_enable_it_on_restart() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        storage
            .replace_atomically(&SavedSettings::default())
            .unwrap();

        let temporary = storage.screenshot_retention_temporary();
        let enabled = SavedSettings {
            screenshot_retention_enabled: true,
            ..SavedSettings::default()
        };
        fs::write(&temporary, serde_json::to_vec(&enabled).unwrap()).unwrap();
        let newer = fs::metadata(primary).unwrap().modified().unwrap() + Duration::from_secs(2);
        fs::OpenOptions::new()
            .write(true)
            .open(&temporary)
            .unwrap()
            .set_modified(newer)
            .unwrap();

        assert!(!storage.load_recovering().screenshot_retention_enabled);
    }

    #[test]
    fn a_corrupt_primary_is_retained_and_a_valid_previous_is_restored() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        fs::write(&primary, b"{broken").unwrap();
        fs::write(
            primary.with_extension("previous"),
            serde_json::to_vec(&history_setting(false)).unwrap(),
        )
        .unwrap();

        let loaded = storage.load_recovering();

        assert!(!loaded.history_enabled);
        assert!(primary.exists());
        assert!(fs::read_dir(directory.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("settings.json.corrupt-")
        }));
    }

    #[test]
    fn an_atomic_replace_keeps_the_previous_complete_document() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        storage.replace_atomically(&history_setting(true)).unwrap();
        storage.replace_atomically(&history_setting(false)).unwrap();

        assert!(!parse_settings(&fs::read(&primary).unwrap()).history_enabled);
        assert!(
            parse_settings(&fs::read(primary.with_extension("previous")).unwrap()).history_enabled
        );
        assert!(!primary.with_extension("tmp").exists());
    }

    #[test]
    fn a_missing_profile_requires_an_explicit_first_run_choice() {
        let directory = tempdir().unwrap();
        let storage = SettingsStorage::new(directory.path().join("settings.json"));

        let loaded = storage.load_recovering_with_origin();

        assert!(loaded.needs_first_run_choice);
        assert_eq!(loaded.settings, SavedSettings::default());
    }

    #[test]
    fn installer_locale_survives_deferred_launch_and_cancelled_first_run() {
        let directory = tempdir().unwrap();
        let installation = directory.path().join("installation");
        fs::create_dir(&installation).unwrap();
        fs::write(
            installation.join(crate::installer_locale::SEED_FILE_NAME),
            "russian",
        )
        .unwrap();
        let primary = directory.path().join("profile/settings.json");
        let storage = SettingsStorage::new(primary.clone());

        // The installer did not launch the app, and the user can cancel the
        // first-run prompt. Neither condition may discard the language seed.
        for _ in 0..2 {
            let loaded = storage.load_recovering_with_installer_locale(
                crate::installer_locale::load_from_directory(&installation)
                    .map(|seed| seed.locale()),
            );
            assert!(loaded.needs_first_run_choice);
            assert_eq!(
                loaded.settings.ui_locale,
                crate::localization::UiLocale::Russian
            );
            assert!(!primary.exists());
        }

        let loaded = storage
            .load_recovering_with_installer_locale(Some(crate::localization::UiLocale::Russian));
        storage.replace_atomically(&loaded.settings).unwrap();
        fs::write(
            installation.join(crate::installer_locale::SEED_FILE_NAME),
            "english",
        )
        .unwrap();
        let restarted = storage.load_recovering_with_installer_locale(
            crate::installer_locale::load_from_directory(&installation).map(|seed| seed.locale()),
        );
        assert!(!restarted.needs_first_run_choice);
        assert_eq!(
            restarted.settings.ui_locale,
            crate::localization::UiLocale::Russian
        );
    }

    #[test]
    fn installer_locale_never_overwrites_a_stored_preference_including_system() {
        for locale in [
            crate::localization::UiLocale::French,
            crate::localization::UiLocale::System,
        ] {
            let directory = tempdir().unwrap();
            let primary = directory.path().join("settings.json");
            let storage = SettingsStorage::new(primary.clone());
            let settings = SavedSettings {
                ui_locale: locale,
                history_enabled: false,
                ..SavedSettings::default()
            };
            storage.replace_atomically(&settings).unwrap();
            let before = fs::read(&primary).unwrap();

            let loaded = storage.load_recovering_with_installer_locale(Some(
                crate::localization::UiLocale::Russian,
            ));

            assert_eq!(loaded.settings.ui_locale, locale);
            assert!(!loaded.settings.history_enabled);
            assert_eq!(fs::read(&primary).unwrap(), before);
        }
    }

    #[test]
    fn legacy_installer_locale_does_not_change_an_existing_profile_even_without_a_locale() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        fs::write(&primary, br#"{"history_enabled":false}"#).unwrap();
        let storage = SettingsStorage::new(primary);

        let loaded = storage
            .load_recovering_with_installer_locale(Some(crate::localization::UiLocale::Russian));

        assert!(!loaded.needs_first_run_choice);
        assert!(!loaded.settings.history_enabled);
        assert_eq!(
            loaded.settings.ui_locale,
            crate::localization::UiLocale::System
        );
    }

    const INSTALLATION_ONE: &str = "01234567-89ab-cdef-0123-456789abcdef";
    const INSTALLATION_TWO: &str = "11234567-89ab-cdef-0123-456789abcdef";

    fn russian_installation(id: &str) -> crate::installer_locale::InstallerLanguage {
        crate::installer_locale::InstallerLanguage::Request {
            locale: crate::localization::UiLocale::Russian,
            installation_id: id.to_owned(),
        }
    }

    fn applied_installation(settings: &SavedSettings) -> Option<String> {
        serde_json::to_value(settings).unwrap()["applied_installer_language_id"]
            .as_str()
            .map(str::to_owned)
    }

    #[test]
    fn installer_request_overrides_system_once_and_a_new_installation_applies_again() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        let saved = SavedSettings {
            history_enabled: false,
            selected_model_id: Some("existing-model".into()),
            ..SavedSettings::default()
        };
        storage.replace_atomically(&saved).unwrap();
        let request = russian_installation(INSTALLATION_ONE);
        let loaded = storage.load_recovering_with_installer_language(Some(&request));
        assert_eq!(
            loaded.settings.ui_locale,
            crate::localization::UiLocale::Russian
        );
        assert!(
            !loaded.needs_first_run_choice,
            "upgrade must not repeat the model choice"
        );
        assert!(!loaded.settings.history_enabled);
        assert_eq!(
            loaded.settings.selected_model_id.as_deref(),
            Some("existing-model")
        );
        let committed = parse_settings(&fs::read(&primary).unwrap());
        assert_eq!(committed.ui_locale, crate::localization::UiLocale::Russian);
        assert_eq!(
            applied_installation(&committed).as_deref(),
            Some(INSTALLATION_ONE)
        );

        let mut state = AppState::new(
            "existing-model".into(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &loaded.settings,
        );
        state.ui_locale = crate::localization::UiLocale::French;
        storage
            .replace_atomically(&SavedSettings::from_state(&state))
            .unwrap();
        let restarted = storage.load_recovering_with_installer_language(Some(&request));
        assert_eq!(
            restarted.settings.ui_locale,
            crate::localization::UiLocale::French,
            "an in-app language change must survive the unchanged installer file"
        );
        let reinstall = storage
            .load_recovering_with_installer_language(Some(&russian_installation(INSTALLATION_TWO)));
        assert_eq!(
            reinstall.settings.ui_locale,
            crate::localization::UiLocale::Russian
        );
        assert_eq!(
            applied_installation(&reinstall.settings).as_deref(),
            Some(INSTALLATION_TWO)
        );
        assert!(!reinstall.needs_first_run_choice);
    }

    #[test]
    fn installer_request_fresh_cancel_keeps_onboarding_pending_until_choice_is_saved() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        let request = russian_installation(INSTALLATION_ONE);
        for _ in 0..2 {
            let loaded = storage.load_recovering_with_installer_language(Some(&request));
            assert!(loaded.needs_first_run_choice);
            assert_eq!(
                loaded.settings.ui_locale,
                crate::localization::UiLocale::Russian
            );
            assert!(
                !primary.exists(),
                "opening/cancelling onboarding must not create a complete profile"
            );
            assert!(!primary.with_extension("tmp").exists());
        }
        let loaded = storage.load_recovering_with_installer_language(Some(&request));
        let accepted = apply_first_run_choice(
            loaded.settings,
            FirstRunChoice {
                download_recommended_speech_model: false,
                speech_model_id: "whisper-large-v3-turbo",
            },
        );
        storage.replace_atomically(&accepted).unwrap();
        assert_eq!(
            applied_installation(&parse_settings(&fs::read(&primary).unwrap())).as_deref(),
            Some(INSTALLATION_ONE)
        );
        let restarted = storage.load_recovering_with_installer_language(Some(&request));
        assert!(!restarted.needs_first_run_choice);
        assert!(
            restarted
                .settings
                .transcription_providers
                .iter()
                .all(|provider| !provider.enabled)
        );
    }

    #[test]
    fn installer_request_marker_survives_recovery_and_app_state_saves() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let original = serde_json::json!({"ui_locale":"french", "history_enabled":false,
            "applied_installer_language_id":INSTALLATION_ONE});
        fs::write(primary.with_extension("previous"), original.to_string()).unwrap();
        fs::write(&primary, "broken").unwrap();
        let storage = SettingsStorage::new(primary.clone());
        let loaded = storage
            .load_recovering_with_installer_language(Some(&russian_installation(INSTALLATION_ONE)));
        assert_eq!(
            loaded.settings.ui_locale,
            crate::localization::UiLocale::French
        );
        assert!(!loaded.needs_first_run_choice);
        assert!(!loaded.settings.history_enabled);
        let state = AppState::new(
            "existing-model".into(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &loaded.settings,
        );
        storage
            .replace_atomically(&SavedSettings::from_state(&state))
            .unwrap();
        assert_eq!(
            applied_installation(&parse_settings(&fs::read(primary).unwrap())).as_deref(),
            Some(INSTALLATION_ONE)
        );
    }

    #[test]
    fn installer_request_failed_persistence_keeps_old_file_and_retries_without_consuming() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let previous = primary.with_extension("previous");
        let backup = br#"{"ui_locale":"english","history_enabled":true}"#;
        fs::write(&previous, backup).unwrap();
        thread::sleep(Duration::from_millis(20));
        let original = serde_json::json!({"ui_locale":"system", "history_enabled":false,
            "applied_installer_language_id":INSTALLATION_ONE})
        .to_string();
        fs::write(&primary, &original).unwrap();
        let blocked_temporary = primary.with_extension("installer-language.tmp");
        fs::create_dir(&blocked_temporary).unwrap();
        let storage = SettingsStorage::new(primary.clone());
        let request = russian_installation(INSTALLATION_TWO);
        let failed = storage.load_recovering_with_installer_language(Some(&request));
        assert_eq!(
            failed.settings.ui_locale,
            crate::localization::UiLocale::Russian
        );
        assert_eq!(
            applied_installation(&failed.settings).as_deref(),
            Some(INSTALLATION_ONE)
        );
        assert!(!failed.needs_first_run_choice);
        assert_eq!(fs::read_to_string(&primary).unwrap(), original);
        assert!(
            !primary.with_extension("tmp").exists(),
            "failed request must not be a consumed recovery candidate"
        );
        fs::remove_dir(blocked_temporary).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            // Real ReplaceFileW failure after the complete request temporary
            // has been flushed. Read sharing allows startup to read primary;
            // withholding write/delete sharing prevents its replacement.
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0x0000_0001) // FILE_SHARE_READ
                .open(&primary)
                .unwrap();
            let failed = storage.load_recovering_with_installer_language(Some(&request));
            assert_eq!(
                failed.settings.ui_locale,
                crate::localization::UiLocale::Russian
            );
            assert_eq!(
                applied_installation(&failed.settings).as_deref(),
                Some(INSTALLATION_ONE)
            );
            let failed_request = primary.with_extension("installer-language.tmp");
            assert_eq!(
                applied_installation(&parse_settings(&fs::read(failed_request).unwrap()))
                    .as_deref(),
                Some(INSTALLATION_TWO),
                "the complete request existed before ReplaceFileW failed"
            );
            let recovered = storage.load_recovering_with_origin();
            assert_eq!(
                recovered.settings.ui_locale,
                crate::localization::UiLocale::System
            );
            assert_eq!(
                applied_installation(&recovered.settings).as_deref(),
                Some(INSTALLATION_ONE),
                "a failed request temporary must never count as consumed on restart"
            );
            assert!(!recovered.needs_first_run_choice);
            assert_eq!(fs::read_to_string(&primary).unwrap(), original);
            assert_eq!(fs::read(&previous).unwrap(), backup);
            drop(held);
        }
        let retried = storage.load_recovering_with_installer_language(Some(&request));
        assert_eq!(
            retried.settings.ui_locale,
            crate::localization::UiLocale::Russian
        );
        assert_eq!(
            applied_installation(&retried.settings).as_deref(),
            Some(INSTALLATION_TWO)
        );
        assert!(!retried.settings.history_enabled);
    }

    #[test]
    fn installer_locale_preserves_the_explicit_locale_of_the_recovered_candidate() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        fs::write(
            primary.with_extension("previous"),
            br#"{"ui_locale":"system","history_enabled":false}"#,
        )
        .unwrap();
        fs::write(&primary, b"broken").unwrap();
        let storage = SettingsStorage::new(primary.clone());

        let loaded = storage
            .load_recovering_with_installer_locale(Some(crate::localization::UiLocale::Russian));

        assert!(!loaded.needs_first_run_choice);
        assert_eq!(
            loaded.settings.ui_locale,
            crate::localization::UiLocale::System
        );
        assert!(!loaded.settings.history_enabled);
        assert_eq!(
            parse_settings(&fs::read(primary).unwrap()).ui_locale,
            crate::localization::UiLocale::System
        );
    }

    #[test]
    fn an_existing_valid_profile_never_reopens_first_run() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary);
        storage.replace_atomically(&history_setting(false)).unwrap();

        let loaded = storage.load_recovering_with_origin();

        assert!(!loaded.needs_first_run_choice);
        assert!(!loaded.settings.history_enabled);
    }

    #[test]
    fn an_unrecoverable_profile_is_quarantined_and_requires_a_choice() {
        let directory = tempdir().unwrap();
        let primary = directory.path().join("settings.json");
        let storage = SettingsStorage::new(primary.clone());
        fs::write(&primary, b"{broken").unwrap();

        let loaded = storage.load_recovering_with_origin();

        assert!(loaded.needs_first_run_choice);
        assert!(fs::read_dir(directory.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("settings.json.corrupt-")
        }));
    }

    #[test]
    fn a_new_installation_translates_into_the_windows_language() {
        let codes = |list: &[&str]| {
            list.iter()
                .map(|code| (*code).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            super::system_translation_pair(&codes(&["ru", "en"])),
            (TranslationLanguage::Russian, TranslationLanguage::English)
        );
        assert_eq!(
            super::system_translation_pair(&codes(&["de"])),
            (TranslationLanguage::German, TranslationLanguage::English)
        );
        assert_eq!(
            super::system_translation_pair(&codes(&["en"])),
            (TranslationLanguage::English, TranslationLanguage::Spanish)
        );
        assert_eq!(
            super::system_translation_pair(&codes(&["sv", "pt", "en"])),
            (
                TranslationLanguage::PortugueseBrazil,
                TranslationLanguage::English
            ),
            "a language without translation support is skipped"
        );
        for (code, language) in [
            ("pl", TranslationLanguage::Polish),
            ("cs", TranslationLanguage::Czech),
            ("tr", TranslationLanguage::Turkish),
        ] {
            assert_eq!(
                super::system_translation_pair(&codes(&[code])),
                (language, TranslationLanguage::English)
            );
        }
        assert_eq!(
            super::system_translation_pair(&[]),
            (TranslationLanguage::English, TranslationLanguage::Spanish)
        );
    }

    #[test]
    fn declining_the_recommended_download_persists_cloud_ready_defaults() {
        let settings = apply_first_run_choice(
            SavedSettings::default(),
            FirstRunChoice {
                download_recommended_speech_model: false,
                speech_model_id: "whisper-large-v3-turbo",
            },
        );
        let state = AppState::new(
            "whisper-large-v3-turbo".to_owned(),
            SpeechOutputMode::OriginalLanguage,
            SpeechBackend::Cpu,
            &settings,
        );

        assert!(!state.local_speech_enabled());
        assert_eq!(settings.transcription_providers.len(), 6);
        assert!(
            settings
                .transcription_providers
                .iter()
                .all(|entry| !entry.enabled)
        );
    }

    #[test]
    fn accepting_the_recommended_download_enables_only_the_local_default() {
        let settings = apply_first_run_choice(
            SavedSettings::default(),
            FirstRunChoice {
                download_recommended_speech_model: true,
                speech_model_id: "whisper-large-v3-turbo",
            },
        );
        let enabled = settings
            .transcription_providers
            .iter()
            .filter(|entry| entry.enabled)
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(enabled, vec!["local"]);
        assert_eq!(
            settings.selected_model_id.as_deref(),
            Some("whisper-large-v3-turbo")
        );
    }
}
