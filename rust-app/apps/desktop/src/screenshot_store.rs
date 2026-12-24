use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use rust_platform_windows::screen_capture::{CaptureError, RgbaFrame};
use rust_protocol::{
    PhysicalRect, RequestId, ScreenTextBlock, ScreenTranslationDirection, SourceContext,
    TranslatedScreenBlock, TranslationBackendCapabilities, TranslationLanguage,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::screen_result::{
    DocumentError, PersistedScreenResult, ScreenResultSnapshot, ScreenTranslationDocument,
};
use crate::screen_translation::result_or_panic;
use crate::translator_status::ScreenUnavailableProvider;

const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_MAX_BYTES: u64 = 500 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScreenshotRetention {
    pub(crate) enabled: bool,
    pub(crate) ttl: Duration,
    pub(crate) max_bytes: u64,
}

impl Default for ScreenshotRetention {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl: DEFAULT_TTL,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScreenshotMetadata {
    pub(crate) request_id: RequestId,
    #[serde(default)]
    pub(crate) revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) checkpoint_blocks: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) route_capabilities: Option<TranslationBackendCapabilities>,
    #[serde(
        default,
        deserialize_with = "ScreenUnavailableProvider::deserialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) unavailable_provider: Option<ScreenUnavailableProvider>,
    pub(crate) crop_x: i32,
    pub(crate) crop_y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) blocks: Vec<ScreenTextBlock>,
    pub(crate) translations: Vec<TranslatedScreenBlock>,
    pub(crate) context: SourceContext,
    #[serde(default)]
    pub(crate) source_language: Option<rust_protocol::TranslationLanguage>,
    #[serde(default)]
    pub(crate) source_uncertain: bool,
    #[serde(default)]
    /// When the source is still unknown, this stores the explicitly requested target.
    pub(crate) target_language: Option<TranslationLanguage>,
    pub(crate) created_unix_ms: u64,
    pub(crate) expires_unix_ms: u64,
    pub(crate) crop_filename: String,
}

impl ScreenshotMetadata {
    fn requested_target(&self) -> Option<TranslationLanguage> {
        self.target_language
            .filter(|_| self.source_language.is_none())
    }

    fn matches_document_path(&self, path: &Path) -> bool {
        let stem = request_stem(self.request_id);
        path.file_stem().and_then(|name| name.to_str()) == Some(stem.as_str())
            && self.crop_filename == format!("{stem}.png")
    }

    fn save_order(&self) -> (u64, u8, usize) {
        if let Some(blocks) = self.checkpoint_blocks {
            (self.revision, 1, blocks)
        } else {
            let phase = if self.translations.is_empty() { 0 } else { 2 };
            (self.revision, phase, 0)
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)] // Consumed by the approved screenshot-history UI in Task 14.
pub(crate) struct StoredScreenshot {
    pub(crate) metadata: ScreenshotMetadata,
    pub(crate) crop: RgbaFrame,
}

pub(crate) struct RestoredScreenTranslation {
    pub(crate) document: ScreenTranslationDocument,
    pub(crate) direction: Option<ScreenTranslationDirection>,
    pub(crate) requested_target: Option<TranslationLanguage>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CleanupReport {
    pub(crate) removed_entries: usize,
    pub(crate) removed_orphans: usize,
    pub(crate) error_count: usize,
    pub(crate) removed_request_ids: Vec<RequestId>,
}

#[derive(Debug, Error)]
pub(crate) enum ScreenshotStoreError {
    #[error("screenshot storage is unavailable: {0}")]
    Io(#[from] std::io::Error),
    #[error("screenshot metadata is invalid: {0}")]
    Metadata(#[from] serde_json::Error),
    #[error("screenshot image is invalid: {0}")]
    Png(String),
    #[error("the image for the latest saved screenshot is unavailable")]
    MissingImage {
        request_id: RequestId,
        created_unix_ms: u64,
        expires_unix_ms: u64,
    },
    #[error("screenshot pixels are invalid: {0}")]
    Pixels(#[from] CaptureError),
    #[error("the stored screenshot dimensions do not match its metadata")]
    #[allow(dead_code)] // Exercised once persisted screenshots are reopened by the UI.
    DimensionMismatch,
    #[error("the stored screen translation document is invalid: {0:?}")]
    Document(DocumentError),
}

pub(crate) struct ScreenshotStore {
    root: PathBuf,
    retention: Mutex<ScreenshotRetention>,
    deleted: Mutex<HashSet<RequestId>>,
    pending_captures: Mutex<HashSet<RequestId>>,
    write_lock: Mutex<()>,
}

impl ScreenshotStore {
    // Register before the asynchronous capture/OCR/write pipeline begins.
    pub(crate) fn register_capture(&self, request_id: RequestId) {
        self.pending_captures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(request_id);
    }

    pub(crate) fn open_default(
        retention: ScreenshotRetention,
    ) -> Result<Self, ScreenshotStoreError> {
        Self::open(
            rust_app_core::product::data_root().join("screen-translations"),
            retention,
        )
    }

    pub(crate) fn open(
        root: impl AsRef<Path>,
        retention: ScreenshotRetention,
    ) -> Result<Self, ScreenshotStoreError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        rust_platform_windows::protect_private_directory(&root)?;
        Ok(Self {
            root,
            retention: Mutex::new(retention),
            deleted: Mutex::new(HashSet::new()),
            pending_captures: Mutex::new(HashSet::new()),
            write_lock: Mutex::new(()),
        })
    }

    #[cfg(test)]
    fn open_at(
        root: impl AsRef<Path>,
        retention: ScreenshotRetention,
    ) -> Result<Self, ScreenshotStoreError> {
        Self::open(root, retention)
    }

    pub(crate) fn persist_crop(
        &self,
        mut metadata: ScreenshotMetadata,
        crop: &RgbaFrame,
    ) -> Result<Option<PathBuf>, ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.was_deleted(metadata.request_id) {
            return Ok(None);
        }
        let retention = *self
            .retention
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !retention.enabled {
            return Ok(None);
        }
        metadata.crop_x = crop.rect.x;
        metadata.crop_y = crop.rect.y;
        metadata.width = crop.rect.width;
        metadata.height = crop.rect.height;
        let retention_expiry = metadata
            .created_unix_ms
            .saturating_add(retention.ttl.as_millis().try_into().unwrap_or(u64::MAX));
        metadata.expires_unix_ms = if metadata.expires_unix_ms == 0 {
            retention_expiry
        } else {
            metadata.expires_unix_ms.min(retention_expiry)
        };
        let stem = request_stem(metadata.request_id);
        metadata.crop_filename = format!("{stem}.png");
        let image = self.root.join(&metadata.crop_filename);
        let document = self.root.join(format!("{stem}.json"));
        let image_temporary = self.root.join(format!("{stem}.png.tmp"));
        let document_temporary = self.root.join(format!("{stem}.json.tmp"));
        let image_previous = self.root.join(format!("{stem}.png.previous"));
        let document_previous = self.root.join(format!("{stem}.json.previous"));

        let incoming = metadata.save_order();
        let stored = fs::read(&document)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ScreenshotMetadata>(&bytes).ok())
            .map(|stored| stored.save_order());
        if stored.is_some_and(|stored| stored > incoming || (stored == incoming && image.is_file()))
        {
            return Ok(Some(document));
        }

        let image_was_missing = !image.is_file();
        // Prepare the sidecar before publishing a new PNG. A failed sidecar
        // write must not leave a capture on disk that history cannot open.
        let staged = write_json(&document_temporary, &metadata).and_then(|()| {
            if image_was_missing {
                write_png(&image_temporary, crop)?;
                rust_platform_windows::replace_file_atomically(
                    &image,
                    &image_temporary,
                    &image_previous,
                )?;
            }
            Ok(())
        });
        if let Err(error) = staged {
            let _ = fs::remove_file(&document_temporary);
            if image_was_missing {
                let _ = fs::remove_file(&image_temporary);
            }
            return Err(error);
        }
        if let Err(error) = rust_platform_windows::replace_file_atomically(
            &document,
            &document_temporary,
            &document_previous,
        ) {
            let _ = fs::remove_file(&document_temporary);
            if image_was_missing && image_previous.is_file() {
                let rollback_backup = self.root.join(format!("{stem}.png.rollback"));
                let _ = rust_platform_windows::replace_file_atomically(
                    &image,
                    &image_previous,
                    &rollback_backup,
                );
                let _ = fs::remove_file(rollback_backup);
            } else if image_was_missing {
                let _ = fs::remove_file(&image);
            }
            return Err(error.into());
        }
        let _ = fs::remove_file(image_previous);
        let _ = fs::remove_file(document_previous);
        self.pending_captures
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&metadata.request_id);
        Ok(Some(document))
    }

    #[cfg(test)]
    pub(crate) fn persist_snapshot(
        &self,
        snapshot: &ScreenResultSnapshot,
        languages: Option<(TranslationLanguage, TranslationLanguage)>,
    ) -> Result<Option<PathBuf>, ScreenshotStoreError> {
        let direction =
            languages.map(
                |(source_language, target_language)| ScreenTranslationDirection {
                    source_language,
                    target_language,
                },
            );
        self.persist_snapshot_version(snapshot, direction, None, None)
    }

    #[cfg(test)]
    pub(crate) fn persist_checkpoint(
        &self,
        snapshot: &ScreenResultSnapshot,
        direction: Option<ScreenTranslationDirection>,
        blocks: usize,
    ) -> Result<Option<PathBuf>, ScreenshotStoreError> {
        self.persist_snapshot_version(snapshot, direction, None, Some(blocks))
    }

    pub(crate) fn persist_snapshot_version(
        &self,
        snapshot: &ScreenResultSnapshot,
        direction: Option<ScreenTranslationDirection>,
        requested_target: Option<TranslationLanguage>,
        checkpoint_blocks: Option<usize>,
    ) -> Result<Option<PathBuf>, ScreenshotStoreError> {
        let Some(crop) = snapshot.crop.as_deref() else {
            return Ok(None);
        };
        self.persist_crop(
            ScreenshotMetadata {
                request_id: snapshot.capture_id,
                revision: snapshot.revision,
                checkpoint_blocks,
                route_capabilities: snapshot
                    .route_capabilities
                    .filter(|_| checkpoint_blocks.is_none()),
                unavailable_provider: snapshot
                    .unavailable_provider
                    .filter(|_| checkpoint_blocks.is_none()),
                crop_x: snapshot.crop_rect.x,
                crop_y: snapshot.crop_rect.y,
                width: snapshot.crop_rect.width,
                height: snapshot.crop_rect.height,
                blocks: snapshot
                    .blocks
                    .iter()
                    .map(|block| ScreenTextBlock {
                        block_id: block.block_id.clone(),
                        source_text: block.source.clone(),
                        bounds: block.bounds,
                        quad: block.quad,
                        fragments: block.fragments.clone(),
                        fragment_quads: block.fragment_quads.clone(),
                        confidence_milli: block.confidence_milli,
                        ocr_readings_disagree: block.ocr_readings_disagree,
                    })
                    .collect(),
                translations: snapshot
                    .blocks
                    .iter()
                    .map(|block| TranslatedScreenBlock {
                        block_id: block.block_id.clone(),
                        translated_text: block.translation.clone(),
                        completion: block.completion,
                        failure_message: block.failure_message.clone(),
                    })
                    .collect(),
                context: snapshot.context.clone(),
                source_language: direction.map(|pair| pair.source_language),
                source_uncertain: snapshot.source_uncertain,
                target_language: direction
                    .map(|pair| pair.target_language)
                    .or(requested_target),
                created_unix_ms: snapshot.created_unix_ms,
                expires_unix_ms: snapshot.expires_unix_ms,
                crop_filename: String::new(),
            },
            crop,
        )
    }

    pub(crate) fn set_retention(&self, retention: ScreenshotRetention) {
        *self
            .retention
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = retention;
    }

    #[allow(dead_code)] // Public module contract; wired to history in Task 14.
    pub(crate) fn load_crop(
        &self,
        request_id: RequestId,
    ) -> Result<Option<StoredScreenshot>, ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.was_deleted(request_id) {
            return Ok(None);
        }
        let stem = request_stem(request_id);
        let document = self.root.join(format!("{stem}.json"));
        if !document.exists() {
            return Ok(None);
        }
        let metadata: ScreenshotMetadata = serde_json::from_slice(&fs::read(&document)?)?;
        if !metadata.matches_document_path(&document) {
            return Err(ScreenshotStoreError::DimensionMismatch);
        }
        self.read_crop_image(metadata)
    }

    fn read_crop_image(
        &self,
        metadata: ScreenshotMetadata,
    ) -> Result<Option<StoredScreenshot>, ScreenshotStoreError> {
        let image = self.root.join(&metadata.crop_filename);
        if !image.is_file() {
            return Ok(None);
        }
        let crop = read_png(
            &image,
            PhysicalRect {
                x: metadata.crop_x,
                y: metadata.crop_y,
                width: metadata.width,
                height: metadata.height,
            },
        )?;
        Ok(Some(StoredScreenshot { metadata, crop }))
    }

    #[allow(dead_code)] // Direct lookup by capture ID is also used by archive tests.
    pub(crate) fn load_result(
        &self,
        request_id: RequestId,
    ) -> Result<Option<RestoredScreenTranslation>, ScreenshotStoreError> {
        self.load_crop(request_id)?
            .map(Self::restore_result)
            .transpose()
    }

    fn restore_result(
        stored: StoredScreenshot,
    ) -> Result<RestoredScreenTranslation, ScreenshotStoreError> {
        let requested_target = stored.metadata.requested_target();
        let direction = stored
            .metadata
            .source_language
            .zip(stored.metadata.target_language)
            .map(
                |(source_language, target_language)| ScreenTranslationDirection {
                    source_language,
                    target_language,
                },
            );
        let document = ScreenTranslationDocument::restore(PersistedScreenResult {
            request_id: stored.metadata.request_id,
            source_uncertain: stored.metadata.source_uncertain,
            route_capabilities: stored
                .metadata
                .route_capabilities
                .filter(|_| stored.metadata.checkpoint_blocks.is_none()),
            unavailable_provider: stored
                .metadata
                .unavailable_provider
                .filter(|_| stored.metadata.checkpoint_blocks.is_none()),
            crop: std::sync::Arc::new(stored.crop),
            blocks: stored.metadata.blocks,
            translations: stored.metadata.translations,
            context: stored.metadata.context,
            revision: stored.metadata.revision,
            created_unix_ms: stored.metadata.created_unix_ms,
            expires_unix_ms: stored.metadata.expires_unix_ms,
        })
        .map_err(ScreenshotStoreError::Document)?;
        Ok(RestoredScreenTranslation {
            document,
            direction,
            requested_target,
        })
    }

    pub(crate) fn load_latest_result(
        &self,
        now_unix_ms: u64,
    ) -> Result<Option<RestoredScreenTranslation>, ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut newest_first = fs::read_dir(&self.root)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|value| value == "json"))
            .filter_map(|path| {
                let metadata: ScreenshotMetadata =
                    serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
                metadata.matches_document_path(&path).then_some(metadata)
            })
            .filter(|metadata| {
                metadata.expires_unix_ms > now_unix_ms
                    && !metadata.blocks.is_empty()
                    && !self.was_deleted(metadata.request_id)
            })
            .collect::<Vec<_>>();
        newest_first.sort_by_cached_key(|metadata| {
            std::cmp::Reverse((metadata.created_unix_ms, metadata.request_id.to_string()))
        });
        let mut newest_error = None;
        for metadata in newest_first {
            let request_id = metadata.request_id;
            let missing = ScreenshotStoreError::MissingImage {
                request_id,
                created_unix_ms: metadata.created_unix_ms,
                expires_unix_ms: metadata.expires_unix_ms,
            };
            let restored = self
                .read_crop_image(metadata)
                .and_then(|stored| stored.ok_or(missing))
                .and_then(Self::restore_result);
            match restored {
                Ok(restored) => return Ok(Some(restored)),
                // The desktop offers to delete the record of a removed picture.
                Err(error @ ScreenshotStoreError::MissingImage { .. })
                    if newest_error.is_none() =>
                {
                    return Err(error);
                }
                Err(error) => {
                    rust_app_core::diagnostics::log_line(&format!(
                        "screen_snapshot_open request={request_id} result=skipped error={error}"
                    ));
                    newest_error.get_or_insert(error);
                }
            }
        }
        newest_error.map_or(Ok(None), Err)
    }

    pub(crate) fn was_deleted(&self, request_id: RequestId) -> bool {
        self.deleted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&request_id)
    }

    fn mark_deleted(&self, request_ids: impl IntoIterator<Item = RequestId>) {
        self.deleted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .extend(request_ids);
    }

    pub(crate) fn delete_now(&self, request_id: RequestId) -> Result<(), ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let stem = request_stem(request_id);
        let paths = [
            "png",
            "png.tmp",
            "png.previous",
            "png.rollback",
            "json.tmp",
            "json.previous",
            "json",
        ]
        .map(|suffix| self.root.join(format!("{stem}.{suffix}")));
        rust_platform_windows::remove_files_if_unlocked(&paths)?;
        self.mark_deleted([request_id]);
        Ok(())
    }

    pub(crate) fn delete_all(&self) -> Result<usize, ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let paths = fs::read_dir(&self.root)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        let mut request_ids = HashSet::new();
        for path in &paths {
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            if let Ok(bytes) = fs::read(path)
                && let Ok(metadata) = serde_json::from_slice::<ScreenshotMetadata>(&bytes)
            {
                request_ids.insert(metadata.request_id);
            }
        }
        let stored_count = request_ids.len();
        let paths = paths
            .into_iter()
            .filter(|path| {
                matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("json" | "png" | "tmp" | "previous" | "rollback")
                )
            })
            .collect::<Vec<_>>();
        rust_platform_windows::remove_files_if_unlocked(&paths)?;
        // Include captures registered before this drain even when OCR has
        // not written metadata yet. The writer lock excludes their writes
        // until the tombstones are installed.
        request_ids.extend(
            self.pending_captures
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .drain(),
        );
        self.mark_deleted(request_ids);
        Ok(stored_count)
    }

    #[allow(dead_code)] // Public module contract; wired to history in Task 14.
    pub(crate) fn save_permanent(
        &self,
        request_id: RequestId,
        destination: &Path,
    ) -> Result<(), ScreenshotStoreError> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.was_deleted(request_id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the temporary screenshot was deleted",
            )
            .into());
        }
        let source = self.root.join(format!("{}.png", request_stem(request_id)));
        let temporary = destination.with_extension("png.tmp");
        let previous = destination.with_extension("png.previous");
        fs::copy(source, &temporary)?;
        rust_platform_windows::replace_file_atomically(destination, &temporary, &previous)?;
        let _ = fs::remove_file(previous);
        Ok(())
    }

    pub(crate) fn cleanup(&self, now_unix_ms: u64) -> CleanupReport {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut report = CleanupReport::default();
        let retention = *self
            .retention
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Ok(directory) = fs::read_dir(&self.root) else {
            report.error_count += 1;
            return report;
        };
        let paths = directory
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        let mut entries = Vec::<StoredEntry>::new();
        let mut referenced_images = std::collections::HashSet::new();
        for path in &paths {
            if path.extension().is_some_and(|extension| extension == "tmp")
                || path
                    .extension()
                    .is_some_and(|extension| extension == "previous")
                || path
                    .extension()
                    .is_some_and(|extension| extension == "rollback")
            {
                match remove_if_present(path) {
                    Ok(()) => report.removed_orphans += 1,
                    Err(_) => report.error_count += 1,
                }
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    // A locked or otherwise unreadable sidecar may still be valid.
                    report.error_count += 1;
                    continue;
                }
            };
            let Ok(metadata) = serde_json::from_slice::<ScreenshotMetadata>(&bytes) else {
                if remove_if_present(path).is_err() {
                    report.error_count += 1;
                } else {
                    report.removed_orphans += 1;
                }
                continue;
            };
            if !metadata.matches_document_path(path) {
                if remove_if_present(path).is_err() {
                    report.error_count += 1;
                } else {
                    report.removed_orphans += 1;
                }
                continue;
            }
            let image = self.root.join(&metadata.crop_filename);
            referenced_images.insert(image.clone());
            let bytes = file_len(path).saturating_add(file_len(&image));
            entries.push(StoredEntry {
                request_id: metadata.request_id,
                document: path.clone(),
                image,
                created_unix_ms: metadata.created_unix_ms,
                expires_unix_ms: metadata.expires_unix_ms,
                recognized: !metadata.blocks.is_empty(),
                bytes,
            });
        }
        for path in paths {
            if path.extension().is_some_and(|extension| extension == "png")
                && !referenced_images.contains(&path)
            {
                // Metadata and image filenames share a stem. A sidecar may
                // have been unreadable or missed by the directory listing.
                match path.with_extension("json").try_exists() {
                    Ok(true) => {}
                    Ok(false) => match remove_if_present(&path) {
                        Ok(()) => report.removed_orphans += 1,
                        Err(_) => report.error_count += 1,
                    },
                    Err(_) => report.error_count += 1,
                }
            }
        }
        // The canonical filename breaks capture-time ties in the same order as Open Latest.
        entries.sort_by(|a, b| {
            (a.created_unix_ms, &a.document).cmp(&(b.created_unix_ms, &b.document))
        });
        let latest = entries
            .iter()
            .rfind(|entry| {
                entry.recognized
                    && entry.expires_unix_ms > now_unix_ms
                    && !self.was_deleted(entry.request_id)
            })
            .map(|entry| entry.request_id);
        entries.retain(|entry| {
            // A missing latest PNG must remain distinguishable from an intentional deletion.
            if entry.expires_unix_ms > now_unix_ms
                && (Some(entry.request_id) == latest || entry.image.is_file())
            {
                return true;
            }
            self.evict_entry(entry, &mut report);
            false
        });
        let mut total = entries.iter().map(|entry| entry.bytes).sum::<u64>();
        for entry in entries {
            if total <= retention.max_bytes {
                break;
            }
            if self.evict_entry(&entry, &mut report) {
                total = total.saturating_sub(entry.bytes);
            }
        }
        report
    }

    fn evict_entry(&self, entry: &StoredEntry, report: &mut CleanupReport) -> bool {
        if remove_pair(&entry.document, &entry.image).is_err() {
            report.error_count += 1;
            return false;
        }
        report.removed_entries += 1;
        report.removed_request_ids.push(entry.request_id);
        self.mark_deleted([entry.request_id]);
        true
    }
}

struct StoredEntry {
    request_id: RequestId,
    document: PathBuf,
    image: PathBuf,
    created_unix_ms: u64,
    expires_unix_ms: u64,
    recognized: bool,
    bytes: u64,
}

fn request_stem(request_id: RequestId) -> String {
    request_id.to_string()
}

fn write_png(path: &Path, crop: &RgbaFrame) -> Result<(), ScreenshotStoreError> {
    encode_png(File::create(path)?, crop)
}

fn encode_png(file: File, crop: &RgbaFrame) -> Result<(), ScreenshotStoreError> {
    let writer = BufWriter::new(&file);
    let mut encoder = png::Encoder::new(writer, crop.rect.width, crop.rect.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| ScreenshotStoreError::Png(error.to_string()))?;
    let packed = tightly_packed_pixels(crop)?;
    writer
        .write_image_data(&packed)
        .map_err(|error| ScreenshotStoreError::Png(error.to_string()))?;
    writer
        .finish()
        .map_err(|error| ScreenshotStoreError::Png(error.to_string()))?;
    // The file is published next. After a power loss its name must not point
    // to pixels that never reached the disk.
    file.sync_all()?;
    Ok(())
}

pub(crate) fn save_frame_permanent(
    crop: &RgbaFrame,
    destination: &Path,
) -> Result<(), ScreenshotStoreError> {
    let write_id = RequestId::new();
    let temporary = destination.with_file_name(format!(".sayflex-{write_id}.tmp"));
    let previous = destination.with_file_name(format!(".sayflex-{write_id}.previous"));
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = result_or_panic(std::io::Error::other("writing the PNG panicked"), || {
        encode_png(file, crop)
    })
    .and_then(|()| {
        // Two windows may intentionally choose the same destination. Only the
        // replacement needs to be serialized once each complete PNG is ready.
        static REPLACE_LOCK: Mutex<()> = Mutex::new(());
        let _lock = REPLACE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rust_platform_windows::replace_file_atomically(destination, &temporary, &previous)?;
        let _ = fs::remove_file(previous);
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[allow(dead_code)] // Used by load_crop once the history surface is connected.
fn read_png(path: &Path, rect: PhysicalRect) -> Result<RgbaFrame, ScreenshotStoreError> {
    let decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    let mut reader = decoder
        .read_info()
        .map_err(|error| ScreenshotStoreError::Png(error.to_string()))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| ScreenshotStoreError::Png("decoded image is too large".to_owned()))?;
    if size > rust_platform_windows::screen_capture::MAX_CAPTURE_BYTES {
        return Err(CaptureError::AllocationTooLarge {
            requested: size as u64,
            limit: rust_platform_windows::screen_capture::MAX_CAPTURE_BYTES,
        }
        .into());
    }
    let mut pixels = vec![0_u8; size];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|error| ScreenshotStoreError::Png(error.to_string()))?;
    if info.width != rect.width
        || info.height != rect.height
        || info.color_type != png::ColorType::Rgba
        || info.bit_depth != png::BitDepth::Eight
    {
        return Err(ScreenshotStoreError::DimensionMismatch);
    }
    pixels.truncate(info.buffer_size());
    RgbaFrame::try_new(rect, rect.width.saturating_mul(4), pixels).map_err(Into::into)
}

fn tightly_packed_pixels(crop: &RgbaFrame) -> Result<Vec<u8>, ScreenshotStoreError> {
    let row_bytes = crop
        .rect
        .width
        .checked_mul(4)
        .ok_or(CaptureError::StrideOverflow {
            width: crop.rect.width,
        })? as usize;
    if crop.stride as usize == row_bytes {
        return Ok(crop.pixels.clone());
    }
    let mut packed = Vec::with_capacity(row_bytes.saturating_mul(crop.rect.height as usize));
    for row in crop.pixels.chunks_exact(crop.stride as usize) {
        packed.extend_from_slice(row.get(..row_bytes).ok_or(CaptureError::StrideTooSmall {
            minimum: row_bytes as u32,
            actual: crop.stride,
        })?);
    }
    Ok(packed)
}

fn write_json(path: &Path, metadata: &ScreenshotMetadata) -> Result<(), ScreenshotStoreError> {
    let mut file = File::create(path)?;
    serde_json::to_writer(&mut file, metadata)?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_pair(document: &Path, image: &Path) -> std::io::Result<()> {
    let document_result = remove_if_present(document);
    let image_result = remove_if_present(image);
    document_result.and(image_result)
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |metadata| metadata.len())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, sync::Arc, time::Duration};

    use rust_platform_windows::screen_capture::RgbaFrame;
    use rust_protocol::{
        BlockCompletion, PhysicalPoint, PhysicalQuad, PhysicalRect, RequestId, ScreenBlockId,
        ScreenTextBlock, ScreenTranslationDirection, SourceContext, TranslatedScreenBlock,
        TranslationBackendCapabilities, TranslationLanguage,
    };
    use tempfile::tempdir;

    use super::{ScreenshotMetadata, ScreenshotRetention, ScreenshotStore, save_frame_permanent};
    use crate::screen_result::{DocumentError, ScreenTranslationDocument, UserTranslationEdit};

    #[test]
    fn default_store_uses_channel_profile_without_touching_other_captures() {
        const CHILD_PROFILE: &str = "SAYFLEX_SCREENSHOT_STORE_TEST_PROFILE";
        const TEST_NAME: &str = "screenshot_store::tests::default_store_uses_channel_profile_without_touching_other_captures";

        // A separate test process is necessary: product selection is cached, and
        // mutating this process's environment would race unrelated storage tests.
        if let Some(profile_name) = std::env::var_os(CHILD_PROFILE) {
            let local = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
            let expected = local.join(profile_name).join("screen-translations");
            let store = ScreenshotStore::open_default(ScreenshotRetention::default()).unwrap();
            assert_eq!(store.root, expected);
            assert!(expected.is_dir());
            return;
        }

        let executable = std::env::current_exe().unwrap();
        let executable_directory = executable.parent().unwrap();
        let mut search_path = vec![executable_directory.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            search_path.extend(std::env::split_paths(&existing));
        }
        let search_path = std::env::join_paths(search_path).unwrap();

        for (test_channel, existing_profile, expected_profile) in [
            (false, "SayFlex", "SayFlex"),
            (true, "SayFlex", "SayFlex-Test-Nvidia"),
            (false, "StyleFlex", "StyleFlex"),
        ] {
            let directory = tempdir().unwrap();
            let app_directory = directory.path().join("app");
            let local = directory.path().join("LocalAppData");
            fs::create_dir_all(&app_directory).unwrap();
            let existing_captures = local.join(existing_profile).join("screen-translations");
            fs::create_dir_all(&existing_captures).unwrap();
            let sentinel = existing_captures.join("existing-user-capture.png");
            fs::write(&sentinel, b"existing capture must be preserved").unwrap();
            let child_executable = app_directory.join(executable.file_name().unwrap());
            if fs::hard_link(&executable, &child_executable).is_err() {
                fs::copy(&executable, &child_executable).unwrap();
            }
            if test_channel {
                fs::write(
                    app_directory.join(rust_app_core::product::TEST_CHANNEL_MARKER),
                    b"",
                )
                .unwrap();
            }
            let result = std::process::Command::new(&child_executable)
                .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD_PROFILE, expected_profile)
                .env("LOCALAPPDATA", &local)
                .env("PATH", &search_path)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "profile {expected_profile}: {}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(
                local
                    .join(expected_profile)
                    .join("screen-translations")
                    .is_dir()
            );
            assert_eq!(
                fs::read(&sentinel).unwrap(),
                b"existing capture must be preserved"
            );
            if !test_channel {
                assert!(!local.join("SayFlex-Test-Nvidia").exists());
            }
            if existing_profile == "StyleFlex" {
                assert!(!local.join("SayFlex").exists());
            }
        }
    }

    fn frame(color: u8) -> RgbaFrame {
        RgbaFrame::try_new(
            PhysicalRect {
                x: -20,
                y: 10,
                width: 2,
                height: 1,
            },
            8,
            vec![color, 2, 3, 255, 4, 5, 6, 255],
        )
        .unwrap()
    }

    fn metadata(request_id: RequestId, created: u64, expires: u64) -> ScreenshotMetadata {
        ScreenshotMetadata {
            request_id,
            revision: 0,
            checkpoint_blocks: None,
            route_capabilities: None,
            unavailable_provider: None,
            crop_x: -20,
            crop_y: 10,
            width: 2,
            height: 1,
            blocks: vec![ScreenTextBlock {
                block_id: ScreenBlockId::from("block-1"),
                source_text: "source".to_owned(),
                bounds: PhysicalRect {
                    x: -20,
                    y: 10,
                    width: 2,
                    height: 1,
                },
                quad: None,
                fragments: Vec::new(),
                fragment_quads: Vec::new(),
                confidence_milli: 900,
                ocr_readings_disagree: false,
            }],
            translations: Vec::new(),
            context: SourceContext::default(),
            source_language: None,
            source_uncertain: false,
            target_language: None,
            created_unix_ms: created,
            expires_unix_ms: expires,
            crop_filename: String::new(),
        }
    }

    #[test]
    fn saved_result_restores_the_reported_route_but_legacy_and_checkpoint_have_none() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let id = RequestId::new();
        let initial = metadata(id, 100, 200);
        let block_id = initial.blocks[0].block_id.clone();
        let mut document = ScreenTranslationDocument::new(
            id,
            std::sync::Arc::new(frame(4)),
            initial.blocks,
            initial.context,
            100,
            200,
        )
        .unwrap();
        let limited = TranslationBackendCapabilities::limited();
        document
            .apply_reported_blocks(
                id,
                0,
                vec![TranslatedScreenBlock {
                    block_id,
                    translated_text: "Перевод".into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                }],
                limited,
            )
            .unwrap();
        let snapshot = document.result_snapshot().unwrap();
        let pair = Some((TranslationLanguage::English, TranslationLanguage::Russian));
        store.persist_snapshot(&snapshot, pair).unwrap();
        let restored = || {
            store
                .load_result(id)
                .unwrap()
                .unwrap()
                .document
                .result_snapshot()
                .unwrap()
                .route_capabilities
        };
        assert_eq!(restored(), Some(limited));
        let mut value =
            serde_json::to_value(store.load_crop(id).unwrap().unwrap().metadata).unwrap();
        let json = directory.path().join(format!("{id}.json"));
        value.as_object_mut().unwrap().remove("route_capabilities");
        std::fs::write(&json, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(restored(), None);
        value["route_capabilities"] = serde_json::to_value(limited).unwrap();
        value["checkpoint_blocks"] = serde_json::json!(1);
        std::fs::write(json, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(restored(), None);
    }

    #[test]
    fn restored_screen_failure_keeps_the_safe_provider_after_an_edit() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let capture = RequestId::new();
        let mut initial = metadata(capture, 100, 200);
        initial.revision = 3;
        initial.source_language = Some(TranslationLanguage::English);
        initial.target_language = Some(TranslationLanguage::Russian);
        let ready = initial.blocks[0].block_id.clone();
        let mut unresolved = initial.blocks[0].clone();
        unresolved.block_id = ScreenBlockId::from("block-2");
        initial.translations = vec![
            TranslatedScreenBlock {
                block_id: ready.clone(),
                translated_text: "Перевод".into(),
                completion: BlockCompletion::Completed,
                failure_message: None,
            },
            TranslatedScreenBlock {
                block_id: unresolved.block_id.clone(),
                translated_text: String::new(),
                completion: BlockCompletion::Failed,
                failure_message: None,
            },
        ];
        initial.blocks.push(unresolved);
        let path = store.persist_crop(initial, &frame(4)).unwrap().unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["unavailable_provider"] = serde_json::json!("azure");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();

        let archived = store.load_latest_result(110).unwrap().unwrap();
        let mut document = archived.document;
        document
            .save_user_edit(&ready, 3, UserTranslationEdit::new("Моя правка"))
            .unwrap();
        let snapshot = document.result_snapshot().unwrap();
        store
            .persist_snapshot_version(&snapshot, archived.direction, None, None)
            .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["revision"], 4);
        assert_eq!(saved["translations"][0]["translated_text"], "Моя правка");
        assert_eq!(saved["unavailable_provider"], "azure");

        let restore_provider = |document: &serde_json::Value| {
            fs::write(&path, serde_json::to_vec(document).unwrap()).unwrap();
            store
                .load_latest_result(110)
                .unwrap()
                .unwrap()
                .document
                .result_snapshot()
                .unwrap()
                .unavailable_provider
        };
        value
            .as_object_mut()
            .unwrap()
            .remove("unavailable_provider");
        assert_eq!(restore_provider(&value), None);
        value["unavailable_provider"] = serde_json::json!({"provider": "unexpected"});
        assert_eq!(restore_provider(&value), None);
        value["unavailable_provider"] = serde_json::json!("provider-not-supported-yet");
        assert_eq!(restore_provider(&value), None);
        value["unavailable_provider"] = serde_json::json!("azure");
        value["checkpoint_blocks"] = serde_json::json!(1);
        assert_eq!(restore_provider(&value), None);
    }

    #[test]
    fn a_stale_snapshot_revision_cannot_overwrite_a_newer_translation_or_pixels() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        let mut newer = metadata(request_id, 100, 200);
        newer.revision = 2;
        newer.translations = vec![TranslatedScreenBlock {
            block_id: ScreenBlockId::from("block-1"),
            translated_text: "newer".to_owned(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }];
        let mut stale = metadata(request_id, 100, 200);
        stale.revision = 1;
        stale.translations = vec![TranslatedScreenBlock {
            block_id: ScreenBlockId::from("block-1"),
            translated_text: "stale".to_owned(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }];

        store.persist_crop(newer, &frame(9)).unwrap();
        store.persist_crop(stale, &frame(1)).unwrap();
        let loaded = store.load_crop(request_id).unwrap().unwrap();

        assert_eq!(loaded.metadata.revision, 2);
        assert_eq!(loaded.metadata.translations[0].translated_text, "newer");
        assert_eq!(loaded.crop.pixels, frame(9).pixels);
    }

    #[test]
    fn a_saved_user_correction_is_persisted_as_the_new_document_revision() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        let block_id = ScreenBlockId::from("block-1");
        let bounds = PhysicalRect {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        };
        let quad = PhysicalQuad {
            points: [
                PhysicalPoint { x: 0, y: 0 },
                PhysicalPoint { x: 2, y: 0 },
                PhysicalPoint { x: 2, y: 1 },
                PhysicalPoint { x: 0, y: 1 },
            ],
        };
        let mut document = ScreenTranslationDocument::new(
            request_id,
            std::sync::Arc::new(frame(4)),
            vec![ScreenTextBlock {
                block_id: block_id.clone(),
                source_text: "Cooldown".to_owned(),
                bounds,
                quad: Some(quad),
                fragments: vec![bounds],
                fragment_quads: vec![quad],
                confidence_milli: 900,
                ocr_readings_disagree: true,
            }],
            SourceContext::default(),
            100,
            200,
        )
        .unwrap();
        document
            .save_user_edit(
                &block_id,
                0,
                UserTranslationEdit::new("перезарядка".to_owned()),
            )
            .unwrap();

        store
            .persist_snapshot(
                &document.result_snapshot().unwrap(),
                Some((TranslationLanguage::English, TranslationLanguage::Russian)),
            )
            .unwrap();
        let loaded = store.load_crop(request_id).unwrap().unwrap();

        assert_eq!(loaded.metadata.revision, 1);
        assert_eq!(loaded.metadata.blocks[0].quad, Some(quad));
        assert_eq!(loaded.metadata.blocks[0].fragment_quads, vec![quad]);
        assert!(loaded.metadata.blocks[0].ocr_readings_disagree);
        assert_eq!(
            loaded.metadata.translations[0].translated_text,
            "перезарядка"
        );
        assert_eq!(
            loaded.metadata.source_language,
            Some(TranslationLanguage::English)
        );
        assert_eq!(
            loaded.metadata.target_language,
            Some(TranslationLanguage::Russian)
        );
        let loaded = store.load_result(request_id).unwrap().unwrap();
        let direction = loaded.direction.unwrap();
        assert_eq!(direction.source_language, TranslationLanguage::English);
        assert_eq!(direction.target_language, TranslationLanguage::Russian);
        let restored = loaded.document;
        assert_eq!(restored.revision(), 1);
        assert_eq!(restored.copy_text().unwrap(), "перезарядка");
        assert_eq!(restored.source_blocks()[0].quad, Some(quad));
        assert_eq!(restored.source_blocks()[0].fragment_quads, vec![quad]);
        let reopened = restored.result_snapshot().unwrap();
        assert!(reopened.blocks[0].ocr_readings_disagree);
        assert_eq!(reopened.blocks[0].confidence_milli, 900);
    }

    #[test]
    fn retry_updates_the_saved_crop_and_deletion_blocks_late_retry_writes() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let capture_id = RequestId::new();
        let retry_id = RequestId::new();
        let metadata = metadata(capture_id, 100, 200);
        let block_id = metadata.blocks[0].block_id.clone();
        let mut document = ScreenTranslationDocument::new(
            capture_id,
            std::sync::Arc::new(frame(4)),
            metadata.blocks,
            metadata.context,
            100,
            200,
        )
        .unwrap();
        document
            .apply_machine_blocks(
                capture_id,
                0,
                vec![TranslatedScreenBlock {
                    block_id: block_id.clone(),
                    translated_text: String::new(),
                    completion: BlockCompletion::Failed,
                    failure_message: Some("protected_values_changed".into()),
                }],
            )
            .unwrap();
        let languages = Some((TranslationLanguage::English, TranslationLanguage::Russian));
        let before = document.result_snapshot().unwrap();
        store.persist_snapshot(&before, languages).unwrap();

        let mut retried = document.retry(retry_id, document.revision(), 110).unwrap();
        retried
            .apply_machine_blocks(
                retry_id,
                retried.revision(),
                vec![TranslatedScreenBlock {
                    block_id,
                    translated_text: "Восстановление".into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                }],
            )
            .unwrap();
        let after = retried.result_snapshot().unwrap();
        store.persist_snapshot(&after, languages).unwrap();
        store.persist_snapshot(&before, languages).unwrap(); // an older write arrived late
        assert!(store.load_crop(retry_id).unwrap().is_none());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);

        let restored = store.load_latest_result(110).unwrap().unwrap().document;
        assert_eq!(restored.request_id(), capture_id);
        assert_eq!(restored.revision(), retried.revision());
        assert_eq!(restored.copy_text().unwrap(), "Восстановление");

        store.delete_now(capture_id).unwrap();
        assert!(store.persist_snapshot(&after, languages).unwrap().is_none());
        assert!(store.load_latest_result(110).unwrap().is_none());
    }

    #[test]
    fn legacy_metadata_without_fragments_restores_bounds_as_one_fragment() {
        let request_id = RequestId::new();
        let mut value = serde_json::to_value(metadata(request_id, 100, 200)).unwrap();
        let old_block = value["blocks"][0].as_object_mut().unwrap();
        old_block.remove("fragments");
        old_block.remove("ocr_readings_disagree");
        let legacy: ScreenshotMetadata = serde_json::from_value(value).unwrap();
        assert!(legacy.blocks[0].fragments.is_empty());
        assert!(legacy.blocks[0].quad.is_none());
        assert!(legacy.blocks[0].fragment_quads.is_empty());
        assert!(!legacy.blocks[0].ocr_readings_disagree);

        let document = ScreenTranslationDocument::new(
            request_id,
            std::sync::Arc::new(frame(4)),
            legacy.blocks,
            SourceContext::default(),
            100,
            200,
        )
        .unwrap();
        let restored = document.source_blocks();

        assert_eq!(restored[0].fragments, vec![restored[0].bounds]);
    }

    #[test]
    fn interrupted_checkpoint_reopens_ready_rows_and_respects_save_order() {
        let directory = tempdir().unwrap();
        let id = RequestId::new();
        let first_id = ScreenBlockId::from("block-1");
        let second_id = ScreenBlockId::from("block-2");
        let direction = ScreenTranslationDirection {
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
        };
        let mut capture = metadata(id, 100, 10_000);
        let mut other = capture.blocks[0].clone();
        other.block_id = second_id.clone();
        other.source_text = "Second original".into();
        capture.blocks.push(other);
        let mut document = ScreenTranslationDocument::new(
            id,
            Arc::new(frame(7)),
            capture.blocks.clone(),
            capture.context.clone(),
            capture.created_unix_ms,
            capture.expires_unix_ms,
        )
        .unwrap();
        let first = document
            .partial_snapshot(&HashMap::from([(first_id.clone(), "Первая".to_owned())]))
            .unwrap();
        {
            let store =
                ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
            store.persist_crop(capture.clone(), &frame(7)).unwrap();
            store
                .persist_checkpoint(&first, Some(direction), 1)
                .unwrap();
            // The asynchronous OCR-only writer may finish after the first checkpoint.
            store.persist_crop(capture, &frame(7)).unwrap();
        }

        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let restored = store.load_latest_result(150).unwrap().unwrap();
        assert_eq!(restored.direction, Some(direction));
        let result = restored.document.result_snapshot().unwrap();
        assert_eq!(result.blocks[0].translation, "Первая");
        assert_eq!(result.blocks[1].completion, BlockCompletion::Failed);
        assert!(restored.document.can_retry());
        assert_eq!(
            restored
                .document
                .retry(RequestId::new(), result.revision, 150)
                .unwrap()
                .machine_input_blocks()[0]
                .block_id,
            second_id
        );

        let png = directory.path().join(format!("{id}.png"));
        let original_png = fs::read(&png).unwrap();
        let mut second = document
            .partial_snapshot(&HashMap::from([
                (first_id.clone(), "Первая".to_owned()),
                (second_id, "Вторая".to_owned()),
            ]))
            .unwrap();
        second.crop = Some(Arc::new(frame(137)));
        store
            .persist_checkpoint(&second, Some(direction), 2)
            .unwrap();
        store
            .persist_checkpoint(&first, Some(direction), 1)
            .unwrap();
        assert_eq!(fs::read(&png).unwrap(), original_png);
        assert_eq!(
            store
                .load_crop(id)
                .unwrap()
                .unwrap()
                .metadata
                .checkpoint_blocks,
            Some(2)
        );

        let final_blocks = second
            .blocks
            .iter()
            .map(|block| TranslatedScreenBlock {
                block_id: block.block_id.clone(),
                translated_text: block.translation.clone(),
                completion: block.completion,
                failure_message: None,
            })
            .collect();
        document.apply_machine_blocks(id, 0, final_blocks).unwrap();
        document
            .save_user_edit(&first_id, 1, UserTranslationEdit::new("Правка"))
            .unwrap();
        store
            .persist_snapshot(
                &document.result_snapshot().unwrap(),
                Some((direction.source_language, direction.target_language)),
            )
            .unwrap();
        store
            .persist_checkpoint(&second, Some(direction), 2)
            .unwrap();
        let final_result = store.load_result(id).unwrap().unwrap();
        assert_eq!(
            final_result.document.copy_text().unwrap(),
            "Правка\n\nВторая"
        );
        assert!(
            store
                .load_crop(id)
                .unwrap()
                .unwrap()
                .metadata
                .checkpoint_blocks
                .is_none()
        );

        store.delete_now(id).unwrap();
        assert!(
            store
                .persist_checkpoint(&second, Some(direction), 2)
                .unwrap()
                .is_none()
        );
        assert!(!png.exists());
        assert!(store.load_result(id).unwrap().is_none());
    }

    #[test]
    fn newest_recognized_capture_wins_even_if_only_its_ocr_was_saved() {
        let directory = tempdir().unwrap();
        let older = RequestId::new();
        let newer = RequestId::new();
        {
            let store =
                ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
            let mut completed = metadata(older, 100, 10_000);
            completed.source_language = Some(TranslationLanguage::English);
            completed.target_language = Some(TranslationLanguage::Russian);
            completed.translations = vec![TranslatedScreenBlock {
                block_id: ScreenBlockId::from("block-1"),
                translated_text: "Старый перевод".into(),
                completion: BlockCompletion::Completed,
                failure_message: None,
            }];
            store.persist_crop(completed, &frame(9)).unwrap();
            let mut pending = metadata(newer, 200, 10_000);
            pending.blocks[0].source_text = "Newest original".into();
            store.persist_crop(pending, &frame(10)).unwrap();
        }
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let restored = store.load_latest_result(300).unwrap().unwrap();
        assert_eq!(restored.document.capture_id(), newer);
        assert!(restored.direction.is_none());
        let snapshot = restored.document.result_snapshot().unwrap();
        assert_eq!(snapshot.blocks[0].source, "Newest original");
        assert!(snapshot.blocks[0].translation.is_empty());
        assert_eq!(snapshot.blocks[0].completion, BlockCompletion::Failed);
        assert!(restored.document.can_retry());

        fs::remove_file(directory.path().join(format!("{newer}.png"))).unwrap();
        assert!(matches!(
            store.load_latest_result(300),
            Err(super::ScreenshotStoreError::MissingImage {
                request_id,
                created_unix_ms: 200,
                expires_unix_ms: 10_000,
            }) if request_id == newer
        ));
    }

    #[test]
    fn a_damaged_newest_image_does_not_hide_the_older_captures() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let ids = [100, 200, 300, 400].map(|created| {
            let id = RequestId::new();
            store
                .persist_crop(metadata(id, created, 1_000), &frame(7))
                .unwrap();
            id
        });
        let image = |id: RequestId| directory.path().join(format!("{id}.png"));
        let opened = || {
            store
                .load_latest_result(500)
                .map(|result| result.unwrap().document.capture_id())
        };
        assert_eq!(opened().unwrap(), ids[3]);

        // A power loss leaves a short file or one that contains only zeros.
        let bytes = fs::read(image(ids[3])).unwrap();
        fs::write(image(ids[3]), &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(opened().unwrap(), ids[2]);
        fs::write(image(ids[2]), vec![0; bytes.len()]).unwrap();
        fs::remove_file(image(ids[1])).unwrap();
        assert_eq!(opened().unwrap(), ids[0]);

        fs::write(image(ids[0]), b"").unwrap();
        assert!(matches!(opened(), Err(super::ScreenshotStoreError::Png(_))));
    }

    #[test]
    fn startup_cleanup_reports_the_missing_latest_image_until_its_record_expires() {
        let directory = tempdir().unwrap();
        let discarded = RequestId::new();
        let available = RequestId::new();
        let latest = RequestId::new();
        let empty = RequestId::new();
        {
            let store =
                ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
            for (id, created, expiry) in [
                (discarded, 100, 1_000),
                (available, 200, 1_000),
                (latest, 300, 500),
                (empty, 400, 1_000),
            ] {
                let mut record = metadata(id, created, expiry);
                if id == empty {
                    record.blocks.clear();
                }
                store.persist_crop(record, &frame(7)).unwrap();
                if id != available {
                    fs::remove_file(directory.path().join(format!("{id}.png"))).unwrap();
                }
            }
        }
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let report = store.cleanup(450);
        assert_eq!(report.error_count, 0);
        assert_eq!(report.removed_entries, 2);
        assert!(report.removed_request_ids.contains(&discarded));
        assert!(report.removed_request_ids.contains(&empty));
        assert!(store.load_crop(latest).unwrap().is_none());
        assert!(store.load_result(latest).unwrap().is_none());
        drop(store);

        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        assert!(matches!(
            store.load_latest_result(451),
            Err(super::ScreenshotStoreError::MissingImage {
                request_id,
                created_unix_ms: 300,
                expires_unix_ms: 500,
            }) if request_id == latest
        ));
        assert_eq!(store.cleanup(500).removed_request_ids, vec![latest]);
        assert_eq!(
            store
                .load_latest_result(500)
                .unwrap()
                .unwrap()
                .document
                .capture_id(),
            available
        );
    }

    #[test]
    fn deleting_the_missing_latest_capture_allows_opening_the_previous_capture() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let older = RequestId::new();
        let latest = RequestId::new();
        store
            .persist_crop(metadata(older, 100, 1_000), &frame(1))
            .unwrap();
        let record = metadata(latest, 200, 1_000);
        store.persist_crop(record.clone(), &frame(2)).unwrap();
        fs::remove_file(directory.path().join(format!("{latest}.png"))).unwrap();
        assert_eq!(store.cleanup(300).removed_entries, 0);

        store.delete_now(latest).unwrap();
        assert!(store.persist_crop(record, &frame(2)).unwrap().is_none());
        drop(store);
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        assert_eq!(
            store
                .load_latest_result(300)
                .unwrap()
                .unwrap()
                .document
                .capture_id(),
            older
        );
    }

    #[test]
    fn missing_latest_image_metadata_still_counts_toward_the_byte_limit() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let id = RequestId::new();
        store
            .persist_crop(metadata(id, 100, 1_000), &frame(7))
            .unwrap();
        fs::remove_file(directory.path().join(format!("{id}.png"))).unwrap();
        let document = directory.path().join(format!("{id}.json"));
        let bytes = fs::metadata(&document).unwrap().len();
        for (limit, removed) in [(bytes, 0), (bytes - 1, 1)] {
            store.set_retention(ScreenshotRetention {
                max_bytes: limit,
                ..ScreenshotRetention::default()
            });
            assert_eq!(store.cleanup(200).removed_entries, removed);
        }
        assert!(!document.exists());
        assert!(store.was_deleted(id));
        assert!(store.load_latest_result(200).unwrap().is_none());
    }

    #[test]
    fn latest_completed_result_can_be_restored_after_restart() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let older = RequestId::new();
        let newer = RequestId::new();
        for (request_id, created, translation) in
            [(older, 100, "старый"), (newer, 200, "исправленный")]
        {
            let mut stored = metadata(request_id, created, 10_000);
            stored.revision = 4;
            stored.source_language = Some(TranslationLanguage::English);
            stored.target_language = Some(TranslationLanguage::Russian);
            stored.translations = vec![TranslatedScreenBlock {
                block_id: ScreenBlockId::from("block-1"),
                translated_text: translation.to_owned(),
                completion: BlockCompletion::Completed,
                failure_message: None,
            }];
            store.persist_crop(stored, &frame(7)).unwrap();
        }

        let loaded = store
            .load_latest_result(1_000)
            .unwrap()
            .expect("latest completed screen result");

        let restored = loaded.document;
        let direction = loaded.direction.unwrap();
        assert_eq!(restored.request_id(), newer);
        assert_eq!(restored.copy_text().unwrap(), "исправленный");
        assert_eq!(direction.source_language, TranslationLanguage::English);
        assert_eq!(direction.target_language, TranslationLanguage::Russian);
    }

    #[test]
    fn an_incomplete_block_does_not_become_safe_after_persistence_and_restart() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        let mut document = ScreenTranslationDocument::new(
            request_id,
            std::sync::Arc::new(frame(4)),
            vec![ScreenTextBlock {
                block_id: ScreenBlockId::from("block-1"),
                source_text: "Cooldown reduced by 25%".to_owned(),
                bounds: PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1,
                },
                quad: None,
                fragments: Vec::new(),
                fragment_quads: Vec::new(),
                confidence_milli: 900,
                ocr_readings_disagree: false,
            }],
            SourceContext::default(),
            100,
            200,
        )
        .unwrap();
        document
            .apply_machine_blocks(
                request_id,
                0,
                vec![TranslatedScreenBlock {
                    block_id: ScreenBlockId::from("block-1"),
                    translated_text: "Перезарядка уменьшена на 25%".to_owned(),
                    completion: BlockCompletion::LimitReached,
                    failure_message: Some("generation limit reached".to_owned()),
                }],
            )
            .unwrap();

        store
            .persist_snapshot(
                &document.result_snapshot().unwrap(),
                Some((TranslationLanguage::English, TranslationLanguage::Russian)),
            )
            .unwrap();
        let restored = store.load_result(request_id).unwrap().unwrap().document;

        assert_eq!(restored.copy_text(), Err(DocumentError::IncompleteBlock));
    }

    #[test]
    fn selected_crop_and_metadata_are_written_atomically_and_load_back() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();

        store
            .persist_crop(metadata(request_id, 100, 200), &frame(1))
            .unwrap();
        let loaded = store.load_crop(request_id).unwrap().unwrap();

        assert_eq!(loaded.metadata.request_id, request_id);
        assert_eq!(loaded.crop.pixels, frame(1).pixels);
        assert!(!fs::read_dir(directory.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "tmp")
        }));
        let forbidden = ["Desktop", "Capture"].concat();
        assert!(!include_str!("screenshot_store.rs").contains(&forbidden));
    }

    #[test]
    fn failed_staging_leaves_no_capture_and_allows_the_same_capture_to_retry() {
        for blocked_suffix in ["json.tmp", "png.tmp"] {
            let directory = tempdir().unwrap();
            let path = directory.path();
            let store = ScreenshotStore::open_at(path, ScreenshotRetention::default()).unwrap();
            let request_id = RequestId::new();
            let stem = super::request_stem(request_id);
            let blocker = path.join(format!("{stem}.{blocked_suffix}"));
            fs::create_dir(&blocker).unwrap();

            assert!(
                store
                    .persist_crop(metadata(request_id, 100, 200), &frame(7))
                    .is_err()
            );
            assert!(blocker.is_dir());
            assert!(!path.join(format!("{stem}.png")).exists());
            assert!(!path.join(format!("{stem}.json")).exists());
            assert_eq!(fs::read_dir(path).unwrap().count(), 1);

            fs::remove_dir(&blocker).unwrap();
            store
                .persist_crop(metadata(request_id, 100, 200), &frame(7))
                .unwrap();
            assert_eq!(store.load_crop(request_id).unwrap().unwrap().crop, frame(7));
        }
    }

    #[test]
    fn explicit_file_save_works_when_temporary_retention_is_disabled() {
        let directory = tempdir().unwrap();
        let destination = directory.path().join("permanent.png");
        let store = ScreenshotStore::open_at(
            directory.path().join("temporary"),
            ScreenshotRetention {
                enabled: false,
                ..ScreenshotRetention::default()
            },
        )
        .unwrap();
        let request_id = RequestId::new();
        assert!(
            store
                .persist_crop(metadata(request_id, 100, 200), &frame(7))
                .unwrap()
                .is_none()
        );

        save_frame_permanent(&frame(7), &destination).unwrap();

        assert!(destination.is_file());
        assert!(!destination.with_extension("png.tmp").exists());
    }

    #[test]
    fn exports_to_the_same_path_keep_one_whole_png_and_leave_other_files_alone() {
        let directory = tempdir().unwrap();
        let destination = directory.path().join("permanent.png");
        let unrelated_temp = destination.with_extension("png.tmp");
        let unrelated_backup = destination.with_extension("png.previous");
        fs::write(&unrelated_temp, "one user's file").unwrap();
        fs::write(&unrelated_backup, "another user's file").unwrap();
        save_frame_permanent(&frame(7), &destination).unwrap();

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for color in [35, 80] {
                let start = &start;
                let destination = &destination;
                scope.spawn(move || {
                    start.wait();
                    save_frame_permanent(&frame(color), destination).unwrap();
                });
            }
        });
        let saved = super::read_png(&destination, frame(7).rect).unwrap();
        assert!([frame(35), frame(80)].contains(&saved));
        assert_eq!(
            fs::read_to_string(unrelated_temp).unwrap(),
            "one user's file"
        );
        assert_eq!(
            fs::read_to_string(unrelated_backup).unwrap(),
            "another user's file"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 3);
    }

    #[test]
    #[cfg(windows)]
    fn busy_export_destination_preserves_the_previous_png_and_allows_retry() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempdir().unwrap();
        let destination = directory.path().join("permanent.png");
        save_frame_permanent(&frame(7), &destination).unwrap();
        let locked = fs::File::options()
            .read(true)
            .share_mode(3) // Allow reads and writes, deny deletion during atomic replacement.
            .open(&destination)
            .unwrap();
        assert!(save_frame_permanent(&frame(35), &destination).is_err());
        assert_eq!(
            super::read_png(&destination, frame(7).rect).unwrap(),
            frame(7)
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        drop(locked);
        save_frame_permanent(&frame(35), &destination).unwrap();
        assert_eq!(
            super::read_png(&destination, frame(35).rect).unwrap(),
            frame(35)
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn default_retention_caps_expiry_at_twenty_four_hours() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        let created = 10_000;

        store
            .persist_crop(metadata(request_id, created, u64::MAX), &frame(1))
            .unwrap();

        assert_eq!(
            store
                .load_crop(request_id)
                .unwrap()
                .unwrap()
                .metadata
                .expires_unix_ms,
            created + 24 * 60 * 60 * 1_000
        );
    }

    #[test]
    fn disabled_retention_writes_nothing() {
        let directory = tempdir().unwrap();
        let store = ScreenshotStore::open_at(
            directory.path(),
            ScreenshotRetention {
                enabled: false,
                ..ScreenshotRetention::default()
            },
        )
        .unwrap();

        assert!(
            store
                .persist_crop(metadata(RequestId::new(), 100, 200), &frame(1))
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn changing_retention_applies_to_future_writes_without_reopening_the_store() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        store.set_retention(ScreenshotRetention {
            enabled: false,
            ..ScreenshotRetention::default()
        });

        assert!(
            store
                .persist_crop(metadata(RequestId::new(), 100, 200), &frame(1))
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn cleanup_expires_entries_and_removes_orphans_without_failing_the_caller() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        store
            .persist_crop(metadata(request_id, 100, 150), &frame(1))
            .unwrap();
        fs::write(directory.path().join("orphan.png"), b"orphan").unwrap();
        fs::write(directory.path().join("interrupted.tmp"), b"temporary").unwrap();

        let report = store.cleanup(151);

        assert!(store.load_crop(request_id).unwrap().is_none());
        assert!(!directory.path().join("orphan.png").exists());
        assert!(!directory.path().join("interrupted.tmp").exists());
        assert_eq!(report.error_count, 0);
        assert_eq!(report.removed_request_ids, vec![request_id]);
        assert!(
            store
                .persist_crop(metadata(request_id, 100, 150), &frame(9))
                .unwrap()
                .is_none(),
            "a late persistence task must not resurrect an expired screenshot"
        );
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_keeps_the_image_when_its_metadata_cannot_be_read() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        store
            .persist_crop(metadata(request_id, 100, 300), &frame(9))
            .unwrap();
        let stem = super::request_stem(request_id);
        let document = directory.path().join(format!("{stem}.json"));
        let image = directory.path().join(format!("{stem}.png"));
        let orphan = directory.path().join("orphan.png");
        fs::write(&orphan, b"orphan").unwrap();

        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&document)
            .unwrap();
        assert!(fs::read(&document).is_err());
        let report = store.cleanup(150);
        assert!(image.is_file());
        assert!(!orphan.exists());
        assert_eq!(report.removed_entries, 0);
        assert_eq!(report.removed_orphans, 1);
        assert_eq!(report.error_count, 1);

        drop(locked);
        assert!(store.load_crop(request_id).unwrap().is_some());
        assert_eq!(store.cleanup(301).removed_request_ids, vec![request_id]);
    }

    #[test]
    fn cleanup_failure_is_reported_without_becoming_a_control_flow_error() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("store");
        let store = ScreenshotStore::open_at(&root, ScreenshotRetention::default()).unwrap();
        fs::remove_dir(&root).unwrap();

        let report = store.cleanup(1_000);

        assert_eq!(report.error_count, 1);
    }

    #[test]
    fn size_limit_evicts_the_oldest_entry_first() {
        let directory = tempdir().unwrap();
        let store = ScreenshotStore::open_at(
            directory.path(),
            ScreenshotRetention {
                enabled: true,
                ttl: Duration::from_secs(86_400),
                max_bytes: u64::MAX,
            },
        )
        .unwrap();
        let oldest = RequestId::new();
        let newest = RequestId::new();
        store
            .persist_crop(metadata(oldest, 100, 10_000), &frame(1))
            .unwrap();
        store
            .persist_crop(metadata(newest, 200, 10_000), &frame(2))
            .unwrap();
        let newest_stem = super::request_stem(newest);
        let newest_bytes = fs::metadata(directory.path().join(format!("{newest_stem}.json")))
            .unwrap()
            .len()
            + fs::metadata(directory.path().join(format!("{newest_stem}.png")))
                .unwrap()
                .len();
        let limited = ScreenshotStore::open_at(
            directory.path(),
            ScreenshotRetention {
                enabled: true,
                ttl: Duration::from_secs(86_400),
                max_bytes: newest_bytes,
            },
        )
        .unwrap();

        let report = limited.cleanup(300);

        assert!(limited.load_crop(oldest).unwrap().is_none());
        assert!(limited.load_crop(newest).unwrap().is_some());
        assert_eq!(report.removed_request_ids, vec![oldest]);
    }

    #[cfg(windows)]
    #[test]
    fn locked_capture_stays_in_history_until_delete_can_remove_every_copy() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Foundation::ERROR_SHARING_VIOLATION,
            Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
        };

        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let older = RequestId::new();
        let latest = RequestId::new();
        let pending = RequestId::new();
        store.register_capture(pending);
        store
            .persist_crop(metadata(older, 100, 300), &frame(1))
            .unwrap();
        store
            .persist_crop(metadata(latest, 150, 300), &frame(9))
            .unwrap();
        let stem = super::request_stem(latest);
        let image = directory.path().join(format!("{stem}.png"));
        let document = directory.path().join(format!("{stem}.json"));
        let recoveries = [
            "png.previous",
            "png.tmp",
            "png.rollback",
            "json.previous",
            "json.tmp",
        ]
        .map(|suffix| directory.path().join(format!("{stem}.{suffix}")));
        let image_bytes = fs::read(&image).unwrap();
        let document_bytes = fs::read(&document).unwrap();
        for path in &recoveries {
            fs::write(path, b"temporary capture bytes").unwrap();
        }

        for locked_path in [&image, &document, &recoveries[3]] {
            let locked = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(locked_path)
                .unwrap();
            for error in [
                store.delete_now(latest).unwrap_err(),
                store.delete_all().unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    super::ScreenshotStoreError::Io(ref error)
                        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
                ));
            }
            assert!(!store.was_deleted(older));
            assert!(!store.was_deleted(latest));
            assert!(!store.was_deleted(pending));
            assert_eq!(fs::read(&image).unwrap(), image_bytes);
            assert_eq!(fs::read(&document).unwrap(), document_bytes);
            for path in &recoveries {
                assert_eq!(fs::read(path).unwrap(), b"temporary capture bytes");
            }
            let restored = store.load_latest_result(200).unwrap().unwrap();
            assert_eq!(restored.document.capture_id(), latest);
            drop(locked);
        }

        store.delete_now(latest).unwrap();
        assert!(store.was_deleted(latest));
        assert!(!image.exists());
        assert!(!document.exists());
        for path in &recoveries {
            assert!(!path.exists(), "{path:?}");
        }
        let restored = store.load_latest_result(200).unwrap().unwrap();
        assert_eq!(restored.document.capture_id(), older);
        assert!(
            store
                .persist_crop(metadata(latest, 150, 300), &frame(9))
                .unwrap()
                .is_none()
        );
        assert_eq!(store.delete_all().unwrap(), 1);
        assert!(store.was_deleted(pending));
        assert!(
            store
                .persist_crop(metadata(pending, 200, 300), &frame(9))
                .unwrap()
                .is_none()
        );
        assert!(store.load_latest_result(200).unwrap().is_none());
    }

    #[test]
    fn delete_now_and_permanent_save_are_independent() {
        let directory = tempdir().unwrap();
        let permanent = directory.path().join("saved.png");
        let store = ScreenshotStore::open_at(
            directory.path().join("store"),
            ScreenshotRetention::default(),
        )
        .unwrap();
        let request_id = RequestId::new();
        store
            .persist_crop(metadata(request_id, 100, 200), &frame(9))
            .unwrap();

        store.save_permanent(request_id, &permanent).unwrap();
        store.delete_now(request_id).unwrap();

        assert!(permanent.exists());
        assert!(store.load_crop(request_id).unwrap().is_none());
    }

    #[test]
    fn delete_now_prevents_a_late_background_write_from_recreating_the_crop() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();

        store.delete_now(request_id).unwrap();
        assert!(
            store
                .persist_crop(metadata(request_id, 100, 200), &frame(9))
                .unwrap()
                .is_none()
        );
        assert!(store.load_crop(request_id).unwrap().is_none());
    }

    #[test]
    fn delete_all_removes_every_temporary_crop_and_blocks_their_late_recreation() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let first = RequestId::new();
        let second = RequestId::new();
        store
            .persist_crop(metadata(first, 100, 200), &frame(1))
            .unwrap();
        store
            .persist_crop(metadata(second, 101, 201), &frame(2))
            .unwrap();

        assert_eq!(store.delete_all().unwrap(), 2);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        assert!(
            store
                .persist_crop(metadata(first, 100, 200), &frame(1))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn registration_does_not_wait_for_an_image_write() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let request_id = RequestId::new();
        let (done, registered) = std::sync::mpsc::channel();
        let store_ref = &store;
        std::thread::scope(|scope| {
            let writer = store.write_lock.lock().unwrap();
            scope.spawn(move || {
                store_ref.register_capture(request_id);
                done.send(()).unwrap();
            });
            let result = registered.recv_timeout(std::time::Duration::from_secs(2));
            drop(writer);
            result.expect("capture registration waited for an image writer");
        });
        store.delete_all().unwrap();
        assert!(store.was_deleted(request_id));
    }

    #[test]
    fn delete_all_invalidates_pending_first_write_but_allows_a_new_capture() {
        let directory = tempdir().unwrap();
        let store =
            ScreenshotStore::open_at(directory.path(), ScreenshotRetention::default()).unwrap();
        let pending = RequestId::new();
        store.register_capture(pending);
        assert_eq!(store.delete_all().unwrap(), 0);
        assert!(
            store
                .persist_crop(metadata(pending, 100, 200), &frame(1))
                .unwrap()
                .is_none()
        );
        let new_capture = RequestId::new();
        store.register_capture(new_capture);
        assert!(
            store
                .persist_crop(metadata(new_capture, 100, 200), &frame(2))
                .unwrap()
                .is_some()
        );
        assert!(store.load_crop(pending).unwrap().is_none());
        assert!(store.load_crop(new_capture).unwrap().is_some());
    }
}
