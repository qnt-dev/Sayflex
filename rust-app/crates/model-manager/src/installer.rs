use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    ModelArtifact, ModelDescriptor,
    artifact_verification::{
        FileStamp, changed_during_verification, tolerate_read_only_receipt_cache,
        verify_file_with_activity, write_receipt,
    },
};

/// Files removed from one catalog-owned model installation.
///
/// `removed_bytes` is the sum of the logical lengths of regular files that no
/// longer exist at their SayFlex-owned paths. It is intentionally not named
/// `freed_bytes`: hard links, compression and filesystem allocation mean only
/// the filesystem can know the physical space reclaimed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemovalReceipt {
    pub removed_files: u64,
    pub removed_bytes: u64,
}

impl RemovalReceipt {
    pub(crate) fn add(&mut self, other: Self) {
        self.removed_files = self.removed_files.saturating_add(other.removed_files);
        self.removed_bytes = self.removed_bytes.saturating_add(other.removed_bytes);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPhase {
    Downloading,
    Verifying,
    Installing,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub phase: InstallPhase,
    pub bytes_received: u64,
    pub total_bytes: u64,
}

pub trait ArtifactFetcher: Send + Sync {
    fn fetch(
        &self,
        url: &str,
        destination: &Path,
        expected_bytes: u64,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<(), ModelInstallError>;
}

#[derive(Debug, Clone)]
pub struct ModelInstaller {
    root: PathBuf,
}

impl ModelInstaller {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The file that an engine loads. Companions lie beside it.
    #[must_use]
    pub fn model_path(&self, model: &ModelDescriptor) -> PathBuf {
        self.file_path(&model.artifact)
    }

    fn file_path(&self, file: &ModelArtifact) -> PathBuf {
        self.root.join(&file.file_name)
    }

    pub fn is_installed(&self, model: &ModelDescriptor) -> Result<bool, ModelInstallError> {
        self.is_installed_with_activity(model, || {})
    }

    /// Like [`Self::is_installed`], with an activity signal after each chunk hashed.
    pub fn is_installed_with_activity(
        &self,
        model: &ModelDescriptor,
        mut activity: impl FnMut(),
    ) -> Result<bool, ModelInstallError> {
        for file in model.files() {
            if !self.is_file_installed(file, &mut activity)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn is_file_installed(
        &self,
        model: &ModelArtifact,
        activity: impl FnMut(),
    ) -> Result<bool, ModelInstallError> {
        let path = self.file_path(model);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let stamp = FileStamp::for_file(&file, &file.metadata()?);
        if stamp.is_some_and(|stamp| verification_receipt_matches(&path, model, stamp)) {
            return Ok(true);
        }
        match verify_file_with_activity(&mut file, model.bytes, &model.sha256, activity) {
            Ok(stamp) => {
                if let Some(stamp) = stamp {
                    if FileStamp::for_path(&path) != Some(stamp) {
                        return Ok(false);
                    }
                    tolerate_read_only_receipt_cache(write_verification_receipt(
                        &path, model, stamp,
                    ))?;
                }
                Ok(true)
            }
            Err(
                ModelInstallError::SizeMismatch { .. } | ModelInstallError::ChecksumMismatch { .. },
            ) => {
                let _ = fs::remove_file(verification_receipt_path(&path));
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub fn ensure_installed(
        &self,
        model: &ModelDescriptor,
        fetcher: &dyn ArtifactFetcher,
        progress: impl FnMut(DownloadProgress),
    ) -> Result<PathBuf, ModelInstallError> {
        self.ensure_installed_with_activity(model, fetcher, progress, || {})
    }

    /// Like [`Self::ensure_installed`], with separate activity during file verification.
    /// Download progress still represents received bytes and installation phases.
    pub fn ensure_installed_with_activity(
        &self,
        model: &ModelDescriptor,
        fetcher: &dyn ArtifactFetcher,
        mut progress: impl FnMut(DownloadProgress),
        mut activity: impl FnMut(),
    ) -> Result<PathBuf, ModelInstallError> {
        let total_bytes = model.total_bytes();
        let mut finished_bytes = 0;
        for file in model.files() {
            self.ensure_file_installed(
                file,
                fetcher,
                |step| {
                    progress(DownloadProgress {
                        phase: step.phase,
                        bytes_received: finished_bytes + step.bytes_received,
                        total_bytes,
                    });
                },
                &mut activity,
            )?;
            finished_bytes += file.bytes;
        }
        progress(DownloadProgress {
            phase: InstallPhase::Ready,
            bytes_received: total_bytes,
            total_bytes,
        });
        Ok(self.model_path(model))
    }

    fn ensure_file_installed(
        &self,
        model: &ModelArtifact,
        fetcher: &dyn ArtifactFetcher,
        mut progress: impl FnMut(DownloadProgress),
        mut activity: impl FnMut(),
    ) -> Result<(), ModelInstallError> {
        let final_path = self.file_path(model);
        if self.is_file_installed(model, &mut activity)?
            || restore_previous_model(&final_path, model, &mut activity)?
        {
            return Ok(());
        }

        fs::create_dir_all(&self.root)?;
        let temporary_path = final_path.with_extension("download");
        if temporary_path
            .metadata()
            .is_ok_and(|metadata| metadata.len() > model.bytes)
        {
            fs::remove_file(&temporary_path)?;
        }

        let result = (|| {
            fetcher.fetch(&model.url, &temporary_path, model.bytes, &mut progress)?;
            progress(DownloadProgress {
                phase: InstallPhase::Verifying,
                bytes_received: model.bytes,
                total_bytes: model.bytes,
            });
            let mut file = open_for_verification(&temporary_path, true)?;
            let mut stamp =
                verify_file_with_activity(&mut file, model.bytes, &model.sha256, &mut activity)?;
            progress(DownloadProgress {
                phase: InstallPhase::Installing,
                bytes_received: model.bytes,
                total_bytes: model.bytes,
            });
            if stamp.is_none() {
                // A filesystem without a stable identity cannot vouch for
                // the staging path across the progress callback.
                drop(file);
                file = open_for_verification(&temporary_path, true)?;
                stamp = verify_file_with_activity(
                    &mut file,
                    model.bytes,
                    &model.sha256,
                    &mut activity,
                )?;
            }
            // Flush the same handle that supplied the verified bytes.
            file.sync_all()?;
            if stamp.is_some_and(|stamp| FileStamp::for_path(&temporary_path) != Some(stamp)) {
                return Err(changed_during_verification());
            }
            let destination = &final_path;
            let published_stamp = install_verified_file(&temporary_path, destination, || {
                confirm_published_model(destination, &file, stamp, model, &mut activity)
            })?;
            if let Some(stamp) = published_stamp {
                write_verification_receipt(&final_path, model, stamp)?;
            }
            Ok(())
        })();

        // A cancelled or interrupted download keeps its partial file so the
        // next attempt resumes; a verification failure does not, because those
        // bytes are known to be wrong.
        if result.as_ref().is_err_and(|error| {
            !matches!(
                error,
                ModelInstallError::Download(_)
                    | ModelInstallError::Io(_)
                    | ModelInstallError::Cancelled
            )
        }) && temporary_path.exists()
        {
            let _ = fs::remove_file(&temporary_path);
        }
        result
    }

    /// Removes every on-disk artifact owned by this model descriptor.
    ///
    /// Callers must unload the engine before invoking this method. Only names
    /// derived from the validated catalog descriptor are accepted; no path is
    /// received from IPC or followed outside `root`.
    pub fn remove(&self, model: &ModelDescriptor) -> Result<RemovalReceipt, ModelInstallError> {
        let mut targets = Vec::new();
        for file in model.files() {
            validate_direct_child_name(&file.file_name)
                .map_err(|()| ModelInstallError::InvalidModel(model.id.clone()))?;
            let final_path = self.file_path(file);
            let receipt = verification_receipt_path(&final_path);
            targets.extend([
                receipt.with_extension("tmp"),
                receipt,
                final_path.with_extension("download"),
                final_path.with_extension("previous"),
                final_path,
            ]);
        }
        let mut removed = RemovalReceipt::default();
        for target in targets {
            ensure_direct_child(&self.root, &target)
                .map_err(|()| ModelInstallError::InvalidModel(model.id.clone()))?;
            removed.add(remove_path_accounted(&target)?);
        }
        Ok(removed)
    }
}

pub(crate) fn validate_direct_child_name(name: &str) -> Result<(), ()> {
    let mut components = Path::new(name).components();
    if matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
    {
        Ok(())
    } else {
        Err(())
    }
}

pub(crate) fn ensure_direct_child(root: &Path, target: &Path) -> Result<(), ()> {
    (target.parent() == Some(root) && target.file_name().is_some())
        .then_some(())
        .ok_or(())
}

pub(crate) fn remove_path_accounted(path: &Path) -> Result<RemovalReceipt, ModelInstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RemovalReceipt::default());
        }
        Err(error) => return Err(error.into()),
    };
    let removed = measure_path(path, &metadata)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(removed)
}

fn measure_path(path: &Path, metadata: &fs::Metadata) -> Result<RemovalReceipt, ModelInstallError> {
    if metadata.file_type().is_symlink() {
        return Ok(RemovalReceipt {
            removed_files: 1,
            removed_bytes: 0,
        });
    }
    if metadata.is_file() {
        return Ok(RemovalReceipt {
            removed_files: 1,
            removed_bytes: metadata.len(),
        });
    }
    if !metadata.is_dir() {
        return Ok(RemovalReceipt::default());
    }
    let mut receipt = RemovalReceipt::default();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child_metadata = fs::symlink_metadata(entry.path())?;
        receipt.add(measure_path(&entry.path(), &child_metadata)?);
    }
    Ok(receipt)
}

#[derive(Debug, Serialize, Deserialize)]
struct VerificationReceipt {
    bytes: u64,
    sha256: String,
    stamp: FileStamp,
}

fn verification_receipt_matches(path: &Path, model: &ModelArtifact, stamp: FileStamp) -> bool {
    let receipt = fs::read(verification_receipt_path(path))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<VerificationReceipt>(&bytes).ok());
    receipt.is_some_and(|receipt| {
        stamp.bytes() == model.bytes
            && receipt.bytes == model.bytes
            && receipt.sha256.eq_ignore_ascii_case(&model.sha256)
            && receipt.stamp == stamp
    })
}

fn write_verification_receipt(
    path: &Path,
    model: &ModelArtifact,
    stamp: FileStamp,
) -> Result<(), ModelInstallError> {
    let receipt = VerificationReceipt {
        bytes: model.bytes,
        sha256: model.sha256.clone(),
        stamp,
    };
    write_receipt(&verification_receipt_path(path), &receipt)
}

fn verification_receipt_path(path: &Path) -> PathBuf {
    let mut value = OsString::from(path.as_os_str());
    value.push(".verified.json");
    PathBuf::from(value)
}

fn open_for_verification(path: &Path, write_access: bool) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(write_access);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Hold off other writers while this handle is being verified and
        // synced. The installer can still rename its path while it is open.
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_DELETE: u32 = 4;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    options.open(path)
}

fn confirm_published_model(
    destination: &Path,
    verified_file: &File,
    stamp: Option<FileStamp>,
    model: &ModelArtifact,
    activity: impl FnMut(),
) -> Result<Option<FileStamp>, ModelInstallError> {
    let mut published = File::open(destination)?;
    let current = FileStamp::for_file(&published, &published.metadata()?);
    if let (Some(before), Some(after)) = (stamp, current)
        && before.matches_after_rename(after)
        && FileStamp::for_file(verified_file, &verified_file.metadata()?) == Some(after)
    {
        return Ok(Some(after));
    }
    verify_file_with_activity(&mut published, model.bytes, &model.sha256, activity)
}

fn restore_previous_model(
    final_path: &Path,
    model: &ModelArtifact,
    mut activity: impl FnMut(),
) -> Result<bool, ModelInstallError> {
    let backup_path = final_path.with_extension("previous");
    if !regular_backup_exists(&backup_path)? {
        return Ok(false);
    }
    let mut file = open_for_verification(&backup_path, false)?;
    let stamp =
        match verify_file_with_activity(&mut file, model.bytes, &model.sha256, &mut activity) {
            Ok(stamp) => stamp,
            Err(
                ModelInstallError::ChecksumMismatch { .. } | ModelInstallError::SizeMismatch { .. },
            ) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
    if stamp.is_some_and(|stamp| FileStamp::for_path(&backup_path) != Some(stamp)) {
        return Err(changed_during_verification());
    }
    fs::rename(&backup_path, final_path)?;
    match confirm_published_model(final_path, &file, stamp, model, activity) {
        Ok(Some(stamp)) => {
            tolerate_read_only_receipt_cache(write_verification_receipt(final_path, model, stamp))?;
        }
        Ok(None) => {}
        Err(error) => {
            let _ = fs::rename(final_path, &backup_path);
            return Err(error);
        }
    }
    Ok(true)
}

fn regular_backup_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "model backup is not a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn install_verified_file(
    temporary_path: &Path,
    final_path: &Path,
    confirm_published: impl FnOnce() -> Result<Option<FileStamp>, ModelInstallError>,
) -> Result<Option<FileStamp>, ModelInstallError> {
    let backup_path = final_path.with_extension("previous");
    // Keep a backup from an interrupted replacement until the replacement
    // is confirmed. This can be the only copy when the last process stopped
    // between moving the old file aside and publishing the new one.
    let has_backup = regular_backup_exists(&backup_path)?;
    let made_backup = !has_backup && final_path.try_exists()?;
    if made_backup {
        fs::rename(final_path, &backup_path)?;
    }

    if let Err(error) = fs::rename(temporary_path, final_path) {
        if made_backup {
            let _ = fs::rename(&backup_path, final_path);
        }
        return Err(error.into());
    }

    let stamp = match confirm_published() {
        Ok(stamp) => stamp,
        Err(error) => {
            if has_backup || made_backup {
                let _ = fs::rename(&backup_path, final_path);
            } else {
                let _ = fs::remove_file(final_path);
            }
            return Err(error);
        }
    };
    if has_backup || made_backup {
        fs::remove_file(backup_path)?;
    }
    Ok(stamp)
}

#[derive(Debug, Error)]
pub enum ModelInstallError {
    #[error("model I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("downloaded model size differs: expected {expected}, got {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("downloaded model checksum differs")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("model download failed: {0}")]
    Download(String),
    #[error("model installation was cancelled")]
    Cancelled,
    #[error("model verification timestamp is invalid: {0}")]
    VerificationTime(String),
    #[error("model verification receipt is invalid: {0}")]
    VerificationReceipt(#[from] serde_json::Error),
    #[error("model bundle descriptor is invalid: {0}")]
    InvalidBundle(String),
    #[error("model descriptor is invalid: {0}")]
    InvalidModel(String),
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write, path::Path};

    use rust_speech_api::{ComputeBackend, SpeechEngineKind};
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    use super::{
        ArtifactFetcher, DownloadProgress, InstallPhase, ModelInstallError, ModelInstaller,
    };
    use crate::{ModelArtifact, ModelDescriptor, ModelTier};

    struct BytesFetcher(Vec<u8>);
    struct InterruptedFetcher;
    struct NoDownload;

    impl ArtifactFetcher for BytesFetcher {
        fn fetch(
            &self,
            _url: &str,
            destination: &Path,
            expected_bytes: u64,
            progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<(), ModelInstallError> {
            let mut file = fs::File::create(destination)?;
            file.write_all(&self.0)?;
            progress(DownloadProgress {
                phase: super::InstallPhase::Downloading,
                bytes_received: self.0.len() as u64,
                total_bytes: expected_bytes,
            });
            Ok(())
        }
    }

    impl ArtifactFetcher for InterruptedFetcher {
        fn fetch(
            &self,
            _url: &str,
            destination: &Path,
            _expected_bytes: u64,
            _progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<(), ModelInstallError> {
            fs::write(destination, b"hel")?;
            Err(ModelInstallError::Download(
                "connection interrupted".to_owned(),
            ))
        }
    }

    impl ArtifactFetcher for NoDownload {
        fn fetch(
            &self,
            _url: &str,
            _destination: &Path,
            _expected_bytes: u64,
            _progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<(), ModelInstallError> {
            panic!("a verified backup should be restored without downloading");
        }
    }

    fn model() -> ModelDescriptor {
        ModelDescriptor {
            id: "test-model".to_owned(),
            display_name: "Test".to_owned(),
            description: "Fixture".to_owned(),
            engine: SpeechEngineKind::WhisperCpp,
            tier: ModelTier::Lightweight,
            artifact: ModelArtifact {
                file_name: "model.bin".to_owned(),
                url: "https://example.invalid/model.bin".to_owned(),
                bytes: 5,
                sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                    .to_owned(),
            },
            companions: Vec::new(),
            compute_backends: vec![ComputeBackend::Cpu],
            supports_speech_translation: true,
        }
    }

    #[test]
    fn installation_is_verified_before_atomic_move() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let mut phases = Vec::new();
        let mut hashed_chunks = 0;

        let path = installer
            .ensure_installed_with_activity(
                &model,
                &BytesFetcher(b"hello".to_vec()),
                |progress| phases.push(progress.phase),
                || hashed_chunks += 1,
            )
            .unwrap();

        assert_eq!(fs::read(path).unwrap(), b"hello");
        assert!(installer.is_installed(&model).unwrap());
        assert!(super::verification_receipt_path(&installer.model_path(&model)).exists());
        assert!(hashed_chunks > 0);
        assert_eq!(
            phases,
            [
                InstallPhase::Downloading,
                InstallPhase::Verifying,
                InstallPhase::Installing,
                InstallPhase::Ready,
            ]
        );
    }

    #[test]
    fn a_model_of_several_files_is_one_installation() {
        struct ByName;
        impl ArtifactFetcher for ByName {
            fn fetch(
                &self,
                url: &str,
                destination: &Path,
                expected_bytes: u64,
                progress: &mut dyn FnMut(DownloadProgress),
            ) -> Result<(), ModelInstallError> {
                let payload: &[u8] = if url.ends_with("vocab.txt") {
                    b"words"
                } else {
                    b"hello"
                };
                BytesFetcher(payload.to_vec()).fetch(url, destination, expected_bytes, progress)
            }
        }

        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let mut model = model();
        model.companions.push(ModelArtifact {
            file_name: "model-vocab.txt".to_owned(),
            url: "https://example.invalid/vocab.txt".to_owned(),
            bytes: 5,
            sha256: format!("{:x}", Sha256::digest(b"words")),
        });
        // The engine's own file comes last: without it nothing looks installed.
        let mut received = Vec::new();
        let mut phases = Vec::new();
        let path = installer
            .ensure_installed(&model, &ByName, |step| {
                assert_eq!(step.total_bytes, 10);
                received.push(step.bytes_received);
                phases.push(step.phase);
            })
            .unwrap();
        assert_eq!(path, directory.path().join("model.bin"));
        assert!(received.is_sorted(), "{received:?}");
        assert_eq!(received.first(), Some(&5));
        assert_eq!(phases.last(), Some(&InstallPhase::Ready));
        assert_eq!(
            phases
                .iter()
                .filter(|phase| **phase == InstallPhase::Ready)
                .count(),
            1
        );
        assert!(installer.is_installed(&model).unwrap());

        // A lost companion alone is fetched again.
        let vocabulary = directory.path().join("model-vocab.txt");
        fs::remove_file(&vocabulary).unwrap();
        assert!(!installer.is_installed(&model).unwrap());
        let mut started_at = None;
        installer
            .ensure_installed(&model, &ByName, |step| {
                started_at.get_or_insert(step.bytes_received);
            })
            .unwrap();
        assert_eq!(fs::read(&vocabulary).unwrap(), b"words");
        assert!(installer.is_installed(&model).unwrap());

        let removed = installer.remove(&model).unwrap();
        assert!(removed.removed_bytes >= 10);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn verification_signals_activity_only_after_hashing_file_chunks() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let payload = vec![42_u8; 1024 * 1024 + 1];
        let mut model = model();
        model.artifact.bytes = payload.len() as u64;
        model.artifact.sha256 = format!("{:x}", Sha256::digest(&payload));
        let mut hashed_chunks = 0;

        assert!(
            !installer
                .is_installed_with_activity(&model, || hashed_chunks += 1)
                .unwrap()
        );
        assert_eq!(hashed_chunks, 0);

        fs::write(installer.model_path(&model), payload).unwrap();
        assert!(
            installer
                .is_installed_with_activity(&model, || hashed_chunks += 1)
                .unwrap()
        );
        assert!(hashed_chunks >= 2);
    }

    #[test]
    fn receipt_rejects_replaced_model_with_same_size_and_mtime() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let path = installer
            .ensure_installed(&model, &BytesFetcher(b"hello".to_vec()), |_| {})
            .unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = directory.path().join("replacement.bin");
        fs::write(&replacement, b"wrong").unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        fs::rename(&path, directory.path().join("original.bin")).unwrap();
        fs::rename(replacement, &path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        assert!(!installer.is_installed(&model).unwrap());
    }

    #[test]
    fn receipt_rejects_overwritten_model_with_same_size_and_mtime() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let path = installer
            .ensure_installed(&model, &BytesFetcher(b"hello".to_vec()), |_| {})
            .unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        // Windows may record adjacent changes in the same timestamp tick.
        std::thread::sleep(std::time::Duration::from_millis(32));
        let mut file = fs::File::options().write(true).open(&path).unwrap();
        file.write_all(b"wrong").unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);

        assert!(!installer.is_installed(&model).unwrap());
    }

    #[test]
    fn legacy_receipt_requires_a_checksum_before_it_can_be_reused() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let path = installer.model_path(&model);
        fs::write(&path, b"wrong").unwrap();
        let modified = fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        fs::write(
            super::verification_receipt_path(&path),
            format!(
                r#"{{"bytes":5,"sha256":"{}","modified_unix_nanos":{modified}}}"#,
                model.artifact.sha256
            ),
        )
        .unwrap();

        assert!(!installer.is_installed(&model).unwrap());
        fs::write(path, b"hello").unwrap();
        assert!(installer.is_installed(&model).unwrap());
    }

    #[test]
    fn installation_rejects_a_download_replaced_after_verification() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let staged = installer.model_path(&model).with_extension("download");
        let result = installer.ensure_installed(&model, &BytesFetcher(b"hello".to_vec()), |step| {
            if step.phase == super::InstallPhase::Installing {
                fs::rename(&staged, directory.path().join("verified-original.bin")).unwrap();
                fs::write(&staged, b"wrong").unwrap();
            }
        });

        assert!(result.is_err());
        assert!(!installer.model_path(&model).exists());
    }

    #[test]
    fn invalid_download_never_replaces_the_model() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        fs::write(installer.model_path(&model), b"older").unwrap();

        let result = installer.ensure_installed(&model, &BytesFetcher(b"wrong".to_vec()), |_| {});

        assert!(matches!(
            result,
            Err(ModelInstallError::ChecksumMismatch { .. })
        ));
        assert_eq!(fs::read(installer.model_path(&model)).unwrap(), b"older");
        assert!(
            !installer
                .model_path(&model)
                .with_extension("download")
                .exists()
        );
    }

    #[test]
    fn valid_download_replaces_an_invalid_previous_file() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        fs::write(installer.model_path(&model), b"older").unwrap();
        fs::write(
            installer.model_path(&model).with_extension("previous"),
            b"stale",
        )
        .unwrap();

        installer
            .ensure_installed(&model, &BytesFetcher(b"hello".to_vec()), |_| {})
            .unwrap();

        assert_eq!(fs::read(installer.model_path(&model)).unwrap(), b"hello");
        assert!(
            !installer
                .model_path(&model)
                .with_extension("previous")
                .exists()
        );
    }

    #[test]
    fn a_verified_backup_can_restore_a_missing_or_invalid_primary_offline() {
        for primary_exists in [false, true] {
            let directory = tempdir().unwrap();
            let installer = ModelInstaller::new(directory.path().to_owned());
            let model = model();
            let final_path = installer.model_path(&model);
            let backup = final_path.with_extension("previous");
            let partial = final_path.with_extension("download");
            if primary_exists {
                fs::write(&final_path, b"wrong").unwrap();
            }
            fs::write(&backup, b"hello").unwrap();
            fs::write(&partial, b"hel").unwrap();
            let mut hashed_chunks = 0;

            let restored = installer
                .ensure_installed_with_activity(&model, &NoDownload, |_| {}, || hashed_chunks += 1)
                .unwrap();

            assert_eq!(restored, final_path);
            assert!(installer.is_installed(&model).unwrap());
            assert!(hashed_chunks > 0);
            assert!(!backup.exists());
            assert_eq!(fs::read(partial).unwrap(), b"hel");
        }
    }

    #[test]
    fn a_failed_retry_keeps_the_older_backup_for_recovery() {
        let directory = tempdir().unwrap();
        let final_path = directory.path().join("model.bin");
        let backup = final_path.with_extension("previous");
        let temporary = final_path.with_extension("download");
        fs::write(&backup, b"older").unwrap();

        let error = super::install_verified_file(&temporary, &final_path, || unreachable!());
        assert!(error.is_err());
        assert_eq!(fs::read(&backup).unwrap(), b"older");

        fs::write(&temporary, b"newer").unwrap();
        let error = super::install_verified_file(&temporary, &final_path, || {
            Err(super::changed_during_verification())
        });
        assert!(error.is_err());
        assert_eq!(fs::read(final_path).unwrap(), b"older");
    }

    #[test]
    fn interrupted_download_is_preserved_for_http_range_resume() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();

        assert!(matches!(
            installer.ensure_installed(&model, &InterruptedFetcher, |_| {}),
            Err(ModelInstallError::Download(_))
        ));
        assert_eq!(
            fs::read(installer.model_path(&model).with_extension("download")).unwrap(),
            b"hel"
        );
    }

    #[test]
    fn remove_deletes_only_files_owned_by_the_model_descriptor() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().to_owned());
        let model = model();
        let final_path = installer.model_path(&model);
        let receipt = super::verification_receipt_path(&final_path);
        let receipt_temporary = receipt.with_extension("tmp");
        let partial = final_path.with_extension("download");
        let previous = final_path.with_extension("previous");
        let unrelated = directory.path().join("keep-me.bin");

        fs::write(&final_path, b"hello").unwrap();
        fs::write(&receipt, b"four").unwrap();
        fs::write(&receipt_temporary, b"tri").unwrap();
        fs::write(&partial, b"tw").unwrap();
        fs::write(&previous, b"1").unwrap();
        fs::write(&unrelated, b"untouched").unwrap();

        let removed = installer.remove(&model).unwrap();

        assert_eq!(removed.removed_files, 5);
        assert_eq!(removed.removed_bytes, 15);
        assert!(!final_path.exists());
        assert!(!receipt.exists());
        assert!(!receipt_temporary.exists());
        assert!(!partial.exists());
        assert!(!previous.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"untouched");
    }

    #[test]
    fn remove_rejects_a_model_file_name_that_escapes_the_root() {
        let directory = tempdir().unwrap();
        let installer = ModelInstaller::new(directory.path().join("models"));
        let mut model = model();
        model.artifact.file_name = "../keep-me.bin".to_owned();
        let sentinel = directory.path().join("keep-me.bin");
        fs::write(&sentinel, b"untouched").unwrap();

        assert!(matches!(
            installer.remove(&model),
            Err(ModelInstallError::InvalidModel(_))
        ));
        assert_eq!(fs::read(sentinel).unwrap(), b"untouched");
    }
}
