use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    ArtifactFetcher, DownloadProgress, InstallPhase, ModelInstallError, RemovalReceipt,
    artifact_verification::{
        FileStamp, changed_during_verification, tolerate_read_only_receipt_cache, verify_file,
        write_receipt,
    },
    installer::{ensure_direct_child, remove_path_accounted, validate_direct_child_name},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleCompression {
    Zstd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleArtifact {
    pub relative_path: String,
    pub url: String,
    /// Bytes and SHA-256 of the network payload. For ordinary artifacts these
    /// are also the installed-file values.
    pub bytes: u64,
    pub sha256: String,
    /// Optional transport compression. Expanded metadata is mandatory when set
    /// and describes the file which becomes part of the installed bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<BundleCompression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_sha256: Option<String>,
}

impl BundleArtifact {
    #[must_use]
    pub fn installed_bytes(&self) -> u64 {
        self.expanded_bytes.unwrap_or(self.bytes)
    }

    #[must_use]
    pub fn installed_sha256(&self) -> &str {
        self.expanded_sha256.as_deref().unwrap_or(&self.sha256)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleDescriptor {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    pub artifacts: Vec<BundleArtifact>,
}

impl BundleDescriptor {
    pub fn validate(&self) -> Result<(), ModelInstallError> {
        if validate_direct_child_name(&self.id).is_err() || self.artifacts.is_empty() {
            return Err(ModelInstallError::InvalidBundle(self.id.clone()));
        }
        let mut paths = BTreeMap::new();
        for artifact in &self.artifacts {
            let relative = Path::new(&artifact.relative_path);
            let compression_metadata_valid = match artifact.compression {
                None => artifact.expanded_bytes.is_none() && artifact.expanded_sha256.is_none(),
                Some(BundleCompression::Zstd) => {
                    artifact.expanded_bytes.is_some_and(|bytes| bytes > 0)
                        && artifact
                            .expanded_sha256
                            .as_ref()
                            .is_some_and(|sha256| sha256.len() == 64)
                }
            };
            if artifact.url.trim().is_empty()
                || artifact.bytes == 0
                || artifact.sha256.len() != 64
                || !compression_metadata_valid
                || relative.is_absolute()
                || relative
                    .components()
                    .any(|component| !matches!(component, Component::Normal(_)))
                || paths.insert(&artifact.relative_path, ()).is_some()
            {
                return Err(ModelInstallError::InvalidBundle(self.id.clone()));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.artifacts.iter().map(|artifact| artifact.bytes).sum()
    }

    #[must_use]
    pub fn installed_bytes(&self) -> u64 {
        self.artifacts
            .iter()
            .map(BundleArtifact::installed_bytes)
            .sum()
    }
}

#[derive(Debug, Clone)]
pub struct BundleInstaller {
    root: PathBuf,
}

impl BundleInstaller {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn bundle_path(&self, bundle: &BundleDescriptor) -> PathBuf {
        self.root.join(&bundle.id)
    }

    pub fn is_installed(&self, bundle: &BundleDescriptor) -> Result<bool, ModelInstallError> {
        bundle.validate()?;
        let root = self.bundle_path(bundle);
        if !root.is_dir() {
            return Ok(false);
        }
        if bundle_receipt_matches(&root, bundle) {
            return Ok(true);
        }
        let mut artifacts = Vec::with_capacity(bundle.artifacts.len());
        for artifact in &bundle.artifacts {
            let path = root.join(&artifact.relative_path);
            let Ok(stamp) = verify_installed_artifact(&path, artifact) else {
                let _ = fs::remove_file(bundle_receipt_path(&root));
                return Ok(false);
            };
            artifacts.push(artifact_receipt(artifact, stamp));
        }
        if artifacts.iter().all(|artifact| artifact.stamp.is_some()) {
            tolerate_read_only_receipt_cache(write_bundle_receipt(&root, bundle, artifacts))?;
        }
        Ok(true)
    }

    pub fn ensure_installed(
        &self,
        bundle: &BundleDescriptor,
        fetcher: &dyn ArtifactFetcher,
        mut progress: impl FnMut(DownloadProgress),
    ) -> Result<PathBuf, ModelInstallError> {
        bundle.validate()?;
        if self.is_installed(bundle)? {
            progress(DownloadProgress {
                phase: InstallPhase::Ready,
                bytes_received: bundle.total_bytes(),
                total_bytes: bundle.total_bytes(),
            });
            return Ok(self.bundle_path(bundle));
        }

        fs::create_dir_all(&self.root)?;
        let final_path = self.bundle_path(bundle);
        let temporary_path = self.root.join(format!(".{}.download", bundle.id));
        remove_directory_if_present(&temporary_path)?;
        fs::create_dir_all(&temporary_path)?;

        let total_bytes = bundle.total_bytes();
        let mut completed_bytes = 0_u64;
        let result = (|| {
            let mut artifacts = Vec::with_capacity(bundle.artifacts.len());
            for artifact in &bundle.artifacts {
                let destination = temporary_path.join(&artifact.relative_path);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                let download_destination = if artifact.compression.is_some() {
                    let file_name = destination
                        .file_name()
                        .ok_or_else(|| ModelInstallError::InvalidBundle(bundle.id.clone()))?;
                    destination.with_file_name(format!(".{}.source", file_name.to_string_lossy()))
                } else {
                    destination.clone()
                };
                fetcher.fetch(
                    &artifact.url,
                    &download_destination,
                    artifact.bytes,
                    &mut |artifact_progress| {
                        progress(DownloadProgress {
                            phase: artifact_progress.phase,
                            bytes_received: completed_bytes
                                .saturating_add(artifact_progress.bytes_received),
                            total_bytes,
                        });
                    },
                )?;
                progress(DownloadProgress {
                    phase: InstallPhase::Verifying,
                    bytes_received: completed_bytes.saturating_add(artifact.bytes),
                    total_bytes,
                });
                let downloaded = verify_file(
                    &mut File::open(&download_destination)?,
                    artifact.bytes,
                    &artifact.sha256,
                )?;
                let stamp = match artifact.compression {
                    None => downloaded,
                    Some(BundleCompression::Zstd) => {
                        expand_zstd(&download_destination, &destination)?;
                        let stamp = verify_installed_artifact(&destination, artifact)?;
                        fs::remove_file(&download_destination)?;
                        stamp
                    }
                };
                artifacts.push(artifact_receipt(artifact, stamp));
                completed_bytes = completed_bytes.saturating_add(artifact.bytes);
            }

            progress(DownloadProgress {
                phase: InstallPhase::Installing,
                bytes_received: total_bytes,
                total_bytes,
            });
            for (artifact, receipt) in bundle.artifacts.iter().zip(&mut artifacts) {
                let path = temporary_path.join(&artifact.relative_path);
                if let Some(stamp) = receipt.stamp {
                    if FileStamp::for_path(&path) != Some(stamp) {
                        return Err(changed_during_verification());
                    }
                } else {
                    receipt.stamp = verify_installed_artifact(&path, artifact)?;
                }
            }
            write_bundle_receipt(&temporary_path, bundle, artifacts)?;
            install_verified_directory(&temporary_path, &final_path)?;
            progress(DownloadProgress {
                phase: InstallPhase::Ready,
                bytes_received: total_bytes,
                total_bytes,
            });
            Ok(final_path)
        })();

        if result.is_err() {
            let _ = remove_directory_if_present(&temporary_path);
        }
        result
    }

    pub fn remove(&self, bundle: &BundleDescriptor) -> Result<(), ModelInstallError> {
        bundle.validate()?;
        remove_directory_if_present(&self.bundle_path(bundle))
    }

    /// Removes the installed bundle together with exact staging and backup
    /// siblings left by an interrupted atomic install.
    pub fn remove_complete(
        &self,
        bundle: &BundleDescriptor,
    ) -> Result<RemovalReceipt, ModelInstallError> {
        bundle.validate()?;
        let targets = [
            self.bundle_path(bundle),
            self.root.join(format!(".{}.download", bundle.id)),
            self.root.join(format!("{}.previous", bundle.id)),
        ];
        let mut removed = RemovalReceipt::default();
        for target in targets {
            ensure_direct_child(&self.root, &target)
                .map_err(|()| ModelInstallError::InvalidBundle(bundle.id.clone()))?;
            removed.add(remove_path_accounted(&target)?);
        }
        Ok(removed)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct BundleReceipt {
    bundle_id: String,
    artifacts: Vec<ArtifactReceipt>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ArtifactReceipt {
    relative_path: String,
    bytes: u64,
    sha256: String,
    stamp: Option<FileStamp>,
}

fn artifact_receipt(artifact: &BundleArtifact, stamp: Option<FileStamp>) -> ArtifactReceipt {
    ArtifactReceipt {
        relative_path: artifact.relative_path.clone(),
        bytes: artifact.installed_bytes(),
        sha256: artifact.installed_sha256().to_owned(),
        stamp,
    }
}

fn bundle_receipt_matches(root: &Path, bundle: &BundleDescriptor) -> bool {
    let receipt_path = bundle_receipt_path(root);
    let receipt: BundleReceipt = match fs::read(&receipt_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        Some(receipt) => receipt,
        None => return false,
    };
    if receipt.bundle_id != bundle.id || receipt.artifacts.len() != bundle.artifacts.len() {
        return false;
    }
    for artifact in &bundle.artifacts {
        let Some(stored) = receipt
            .artifacts
            .iter()
            .find(|stored| stored.relative_path == artifact.relative_path)
        else {
            return false;
        };
        if stored.bytes != artifact.installed_bytes()
            || !stored
                .sha256
                .eq_ignore_ascii_case(artifact.installed_sha256())
            || !stored.stamp.is_some_and(|stamp| {
                stamp.bytes() == artifact.installed_bytes()
                    && FileStamp::for_path(&root.join(&artifact.relative_path)) == Some(stamp)
            })
        {
            return false;
        }
    }
    true
}

fn write_bundle_receipt(
    root: &Path,
    bundle: &BundleDescriptor,
    artifacts: Vec<ArtifactReceipt>,
) -> Result<(), ModelInstallError> {
    let receipt = BundleReceipt {
        bundle_id: bundle.id.clone(),
        artifacts,
    };
    write_receipt(&bundle_receipt_path(root), &receipt)
}

fn bundle_receipt_path(root: &Path) -> PathBuf {
    root.join("bundle.verified.json")
}

fn verify_installed_artifact(
    path: &Path,
    artifact: &BundleArtifact,
) -> Result<Option<FileStamp>, ModelInstallError> {
    verify_file(
        &mut File::open(path)?,
        artifact.installed_bytes(),
        artifact.installed_sha256(),
    )
}

fn expand_zstd(source: &Path, destination: &Path) -> Result<(), ModelInstallError> {
    let source = File::open(source)?;
    let mut decoder = ruzstd::decoding::StreamingDecoder::new(source).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("zstd stream is invalid: {error}"),
        )
    })?;
    let mut destination = File::create(destination)?;
    io::copy(&mut decoder, &mut destination)?;
    Ok(())
}

fn install_verified_directory(
    temporary_path: &Path,
    final_path: &Path,
) -> Result<(), ModelInstallError> {
    let mut backup_name = OsString::from(final_path.as_os_str());
    backup_name.push(".previous");
    let backup_path = PathBuf::from(backup_name);
    remove_directory_if_present(&backup_path)?;
    let had_previous = final_path.exists();
    if had_previous {
        fs::rename(final_path, &backup_path)?;
    }
    if let Err(error) = fs::rename(temporary_path, final_path) {
        if had_previous {
            let _ = fs::rename(&backup_path, final_path);
        }
        return Err(error.into());
    }
    remove_directory_if_present(&backup_path)?;
    Ok(())
}

fn remove_directory_if_present(path: &Path) -> Result<(), ModelInstallError> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::Path};

    use tempfile::tempdir;

    use super::{
        BundleArtifact, BundleCompression, BundleDescriptor, BundleInstaller,
        tolerate_read_only_receipt_cache,
    };
    use crate::{ArtifactFetcher, DownloadProgress, ModelInstallError};

    struct MapFetcher(HashMap<String, Vec<u8>>);

    impl ArtifactFetcher for MapFetcher {
        fn fetch(
            &self,
            url: &str,
            destination: &Path,
            expected_bytes: u64,
            progress: &mut dyn FnMut(DownloadProgress),
        ) -> Result<(), ModelInstallError> {
            let bytes = self
                .0
                .get(url)
                .ok_or_else(|| ModelInstallError::Download("missing fixture".to_owned()))?;
            fs::write(destination, bytes)?;
            progress(DownloadProgress {
                phase: crate::InstallPhase::Downloading,
                bytes_received: bytes.len() as u64,
                total_bytes: expected_bytes,
            });
            Ok(())
        }
    }

    fn bundle() -> BundleDescriptor {
        BundleDescriptor {
            id: "pair-tiny".to_owned(),
            license: None,
            attribution: None,
            artifacts: vec![
                BundleArtifact {
                    relative_path: "ru-en/model.bin".to_owned(),
                    url: "fixture:model".to_owned(),
                    bytes: 5,
                    sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                        .to_owned(),
                    compression: None,
                    expanded_bytes: None,
                    expanded_sha256: None,
                },
                BundleArtifact {
                    relative_path: "ru-en/config.json".to_owned(),
                    url: "fixture:config".to_owned(),
                    bytes: 2,
                    sha256: "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
                        .to_owned(),
                    compression: None,
                    expanded_bytes: None,
                    expanded_sha256: None,
                },
            ],
        }
    }

    fn zstd_bundle(expanded_sha256: &str) -> BundleDescriptor {
        BundleDescriptor {
            id: "firefox-pair".to_owned(),
            license: Some("MPL-2.0".to_owned()),
            attribution: None,
            artifacts: vec![BundleArtifact {
                relative_path: "en-ru/model.bin".to_owned(),
                url: "fixture:model.zst".to_owned(),
                bytes: 44,
                sha256: "cb7f98c7ec6f844d1d212cfa1f63aa554ae184e3e3d806f9b2476216352bc1d9"
                    .to_owned(),
                compression: Some(BundleCompression::Zstd),
                expanded_bytes: Some(31),
                expanded_sha256: Some(expanded_sha256.to_owned()),
            }],
        }
    }

    fn zstd_fixture() -> Vec<u8> {
        vec![
            0x28, 0xb5, 0x2f, 0xfd, 0x24, 0x1f, 0xf9, 0x00, 0x00, 0x66, 0x78, 0x74, 0x72, 0x61,
            0x6e, 0x73, 0x6c, 0x61, 0x74, 0x65, 0x20, 0x74, 0x69, 0x6e, 0x79, 0x20, 0x6d, 0x6f,
            0x64, 0x65, 0x6c, 0x20, 0x66, 0x69, 0x78, 0x74, 0x75, 0x72, 0x65, 0x0a, 0xcb, 0x8e,
            0x0e, 0x1d,
        ]
    }

    #[test]
    fn installs_zstd_artifact_as_verified_expanded_file() {
        let directory = tempdir().unwrap();
        let installer = BundleInstaller::new(directory.path().to_owned());
        let bundle =
            zstd_bundle("5a9aaf6b319b6cdb5f3ef4ff520599018f2df654ddc4d9bb73dcb687092c77b8");
        let fetcher = MapFetcher(HashMap::from([(
            "fixture:model.zst".to_owned(),
            zstd_fixture(),
        )]));

        let path = installer
            .ensure_installed(&bundle, &fetcher, |_| {})
            .unwrap();

        assert_eq!(
            fs::read(path.join("en-ru/model.bin")).unwrap(),
            b"fxtranslate tiny model fixture\n"
        );
        assert_eq!(
            fs::read_dir(path.join("en-ru")).unwrap().count(),
            1,
            "the compressed staging source must not be installed"
        );
        assert!(installer.is_installed(&bundle).unwrap());
    }

    #[test]
    fn rejects_zstd_artifact_when_expanded_hash_is_wrong() {
        let directory = tempdir().unwrap();
        let installer = BundleInstaller::new(directory.path().to_owned());
        let bundle =
            zstd_bundle("0000000000000000000000000000000000000000000000000000000000000000");
        let fetcher = MapFetcher(HashMap::from([(
            "fixture:model.zst".to_owned(),
            zstd_fixture(),
        )]));

        assert!(matches!(
            installer.ensure_installed(&bundle, &fetcher, |_| {}),
            Err(ModelInstallError::ChecksumMismatch { .. })
        ));
        assert!(!installer.bundle_path(&bundle).exists());
    }

    #[test]
    fn reports_download_and_installed_sizes_separately() {
        let bundle =
            zstd_bundle("5a9aaf6b319b6cdb5f3ef4ff520599018f2df654ddc4d9bb73dcb687092c77b8");

        assert_eq!(bundle.total_bytes(), 44);
        assert_eq!(bundle.installed_bytes(), 31);
    }

    #[test]
    fn installs_and_verifies_a_multi_file_bundle_atomically() {
        let directory = tempdir().unwrap();
        let installer = BundleInstaller::new(directory.path().to_owned());
        let fetcher = MapFetcher(HashMap::from([
            ("fixture:model".to_owned(), b"hello".to_vec()),
            ("fixture:config".to_owned(), b"{}".to_vec()),
        ]));
        let path = installer
            .ensure_installed(&bundle(), &fetcher, |_| {})
            .unwrap();

        assert_eq!(fs::read(path.join("ru-en/model.bin")).unwrap(), b"hello");
        assert!(installer.is_installed(&bundle()).unwrap());
    }

    #[test]
    fn receipt_rejects_a_replaced_bundle_asset_with_same_size_and_mtime() {
        let directory = tempdir().unwrap();
        let installer = BundleInstaller::new(directory.path().to_owned());
        let bundle = bundle();
        let fetcher = MapFetcher(HashMap::from([
            ("fixture:model".to_owned(), b"hello".to_vec()),
            ("fixture:config".to_owned(), b"{}".to_vec()),
        ]));
        let root = installer
            .ensure_installed(&bundle, &fetcher, |_| {})
            .unwrap();
        let path = root.join("ru-en/model.bin");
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

        assert!(!installer.is_installed(&bundle).unwrap());
    }

    #[test]
    fn verified_read_only_bundle_does_not_require_receipt_cache_write_access() {
        let permission_denied = ModelInstallError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "packaged bundle is read-only",
        ));

        assert!(tolerate_read_only_receipt_cache(Err(permission_denied)).is_ok());
    }

    #[test]
    fn unexpected_receipt_cache_errors_are_not_hidden() {
        let disk_error = ModelInstallError::Io(std::io::Error::other("disk error"));

        assert!(tolerate_read_only_receipt_cache(Err(disk_error)).is_err());
    }

    #[test]
    fn rejects_path_traversal() {
        let mut invalid = bundle();
        invalid.artifacts[0].relative_path = "../escape.bin".to_owned();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn rejects_bundle_id_path_traversal() {
        let mut invalid = bundle();
        invalid.id = "../escape".to_owned();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn complete_removal_deletes_final_partial_and_backup_but_not_a_sibling() {
        let directory = tempdir().unwrap();
        let installer = BundleInstaller::new(directory.path().to_owned());
        let bundle = bundle();
        let final_path = installer.bundle_path(&bundle);
        let partial = directory.path().join(".pair-tiny.download");
        let previous = directory.path().join("pair-tiny.previous");
        let unrelated = directory.path().join("keep-me");

        fs::create_dir_all(&final_path).unwrap();
        fs::write(final_path.join("model.bin"), b"hello").unwrap();
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("partial.bin"), b"abc").unwrap();
        fs::create_dir_all(&previous).unwrap();
        fs::write(previous.join("old.bin"), b"1234").unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        fs::write(unrelated.join("sentinel"), b"untouched").unwrap();

        let removed = installer.remove_complete(&bundle).unwrap();

        assert_eq!(removed.removed_files, 3);
        assert_eq!(removed.removed_bytes, 12);
        assert!(!final_path.exists());
        assert!(!partial.exists());
        assert!(!previous.exists());
        assert_eq!(fs::read(unrelated.join("sentinel")).unwrap(), b"untouched");
    }
}
