use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::Path,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ModelInstallError;

/// The disk receipt is a cache for verified bytes. A file replacement or a
/// metadata change invalidates it even if the last-write time was preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    volume: u64,
    id: [u8; 16],
}

impl FileStamp {
    pub(crate) fn for_path(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        Self::for_file(&file, &file.metadata().ok()?)
    }

    pub(crate) fn for_file(file: &File, metadata: &Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        platform::file_stamp(file, metadata)
    }

    pub(crate) fn bytes(self) -> u64 {
        self.bytes
    }

    pub(crate) fn matches_after_rename(self, other: Self) -> bool {
        // Renaming may update the metadata change time of the same file.
        self.bytes == other.bytes
            && self.modified == other.modified
            && self.volume == other.volume
            && self.id == other.id
    }
}

pub(crate) fn verify_file(
    file: &mut File,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<Option<FileStamp>, ModelInstallError> {
    verify_file_with_activity(file, expected_bytes, expected_sha256, || {})
}

pub(crate) fn verify_file_with_activity(
    file: &mut File,
    expected_bytes: u64,
    expected_sha256: &str,
    mut activity: impl FnMut(),
) -> Result<Option<FileStamp>, ModelInstallError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "model is not a regular file").into(),
        );
    }
    if metadata.len() != expected_bytes {
        return Err(ModelInstallError::SizeMismatch {
            expected: expected_bytes,
            actual: metadata.len(),
        });
    }

    let before = FileStamp::for_file(file, &metadata);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        activity();
    }

    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(ModelInstallError::ChecksumMismatch {
            expected: expected_sha256.to_owned(),
            actual,
        });
    }

    let after = FileStamp::for_file(file, &file.metadata()?);
    if before != after {
        return Err(changed_during_verification());
    }
    Ok(after)
}

pub(crate) fn changed_during_verification() -> ModelInstallError {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "model file changed during verification",
    )
    .into()
}

pub(crate) fn write_receipt(
    path: &Path,
    receipt: &impl Serialize,
) -> Result<(), ModelInstallError> {
    static WRITER: Mutex<()> = Mutex::new(());
    let bytes = serde_json::to_vec_pretty(receipt)?;
    // The model actor and status probes can verify the same legacy file.
    // Serialize writes to their shared temporary receipt.
    let _writer = WRITER.lock().unwrap_or_else(|error| error.into_inner());
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, bytes)?;
    fs::rename(temporary, path)?;
    Ok(())
}

pub(crate) fn tolerate_read_only_receipt_cache(
    result: Result<(), ModelInstallError>,
) -> Result<(), ModelInstallError> {
    match result {
        Err(ModelInstallError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        ffi::c_void,
        fs::{File, Metadata},
        os::windows::io::AsRawHandle,
    };

    use super::FileStamp;

    // GetFileInformationByHandleEx and its structures are part of the Windows
    // SDK. Rust's stable Windows MetadataExt does not expose these fields.
    const FILE_BASIC_INFO: i32 = 0;
    const FILE_ID_INFO: i32 = 18;

    #[repr(C)]
    #[derive(Default)]
    struct BasicInfo {
        creation_time: i64,
        access_time: i64,
        write_time: i64,
        change_time: i64,
        attributes: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IdInfo {
        volume: u64,
        id: [u8; 16],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            info_class: i32,
            output: *mut c_void,
            output_bytes: u32,
        ) -> i32;
    }

    pub(super) fn file_stamp(file: &File, metadata: &Metadata) -> Option<FileStamp> {
        let mut basic = BasicInfo::default();
        let mut id = IdInfo::default();
        // SAFETY: the File owns a valid handle and each class receives a
        // writable buffer with the matching Win32 layout and size.
        let (has_basic, has_id) = unsafe {
            (
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FILE_BASIC_INFO,
                    (&mut basic as *mut BasicInfo).cast(),
                    size_of::<BasicInfo>() as u32,
                ),
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FILE_ID_INFO,
                    (&mut id as *mut IdInfo).cast(),
                    size_of::<IdInfo>() as u32,
                ),
            )
        };
        (has_basic != 0 && has_id != 0 && basic.change_time > 0 && id.id != [0; 16]).then_some(
            FileStamp {
                bytes: metadata.len(),
                modified: (basic.write_time, 0),
                changed: (basic.change_time, 0),
                volume: id.volume,
                id: id.id,
            },
        )
    }
}

#[cfg(unix)]
mod platform {
    use std::{
        fs::{File, Metadata},
        os::unix::fs::MetadataExt,
    };

    use super::FileStamp;

    pub(super) fn file_stamp(_file: &File, metadata: &Metadata) -> Option<FileStamp> {
        Some(FileStamp {
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            volume: metadata.dev(),
            id: u128::from(metadata.ino()).to_le_bytes(),
        })
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use std::fs::{File, Metadata};

    use super::FileStamp;

    pub(super) fn file_stamp(_file: &File, _metadata: &Metadata) -> Option<FileStamp> {
        None
    }
}
