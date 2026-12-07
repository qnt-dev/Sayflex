//! Storage for transcription service keys.
//!
//! Keys live in their own file, encrypted as a whole, and never in
//! `settings.json`: settings are copied into bug reports and screenshots, and
//! a key must not travel with them. The encryption itself is supplied by the
//! platform — on Windows that is DPAPI in user scope — so this module holds
//! only the part worth testing without a machine: what is stored, how it is
//! written, and what the interface is allowed to show.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

static STORE_WRITES: Mutex<()> = Mutex::new(());
static NEXT_SIBLING_ID: AtomicU64 = AtomicU64::new(0);

/// Encrypts and decrypts for the current user.
pub trait SecretCipher {
    fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>>;
    fn unprotect(&self, ciphertext: &[u8]) -> io::Result<Vec<u8>>;
}

enum ReadSecretsError {
    Failed(io::Error),
    Unreadable {
        ciphertext: Vec<u8>,
        error: io::Error,
    },
}

impl ReadSecretsError {
    fn into_io(self) -> io::Error {
        match self {
            Self::Failed(error) | Self::Unreadable { error, .. } => error,
        }
    }
}

fn read_secrets(
    path: &Path,
    cipher: &impl SecretCipher,
) -> Result<BTreeMap<String, String>, ReadSecretsError> {
    let ciphertext = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(ReadSecretsError::Failed(error)),
    };
    let plaintext = match cipher.unprotect(&ciphertext) {
        Ok(plaintext) => plaintext,
        Err(error) => return Err(ReadSecretsError::Unreadable { ciphertext, error }),
    };
    serde_json::from_slice(&plaintext).map_err(|_| ReadSecretsError::Unreadable {
        ciphertext,
        // A JSON type error can include the rejected string. Keep it out of diagnostics.
        error: io::Error::new(io::ErrorKind::InvalidData, "invalid service key document"),
    })
}

fn invalid_ciphertext(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::InvalidData {
        return true;
    }
    #[cfg(windows)]
    if let Some(code) = error.raw_os_error() {
        use windows_sys::Win32::Foundation::{ERROR_INVALID_DATA, NTE_BAD_DATA};

        // DPAPI reports invalid data as Win32 or crypto errors.
        return code == ERROR_INVALID_DATA as i32 || code == NTE_BAD_DATA;
    }
    false
}

fn unavailable_user_key(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(windows_sys::Win32::Foundation::NTE_BAD_KEY_STATE)
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

pub struct CredentialStore<C: SecretCipher> {
    path: PathBuf,
    cipher: C,
    secrets: BTreeMap<String, String>,
    /// Set when an existing file could not be read, so the interface can say
    /// so instead of silently presenting an empty list of keys.
    recovery_message: Option<String>,
}

impl<C: SecretCipher> CredentialStore<C> {
    /// Opens the store, or starts an empty one.
    ///
    /// A file that cannot be decrypted is not deleted and not treated as
    /// fatal: it usually means the profile was copied to another machine or
    /// another Windows account, where by design the blob is unreadable. A
    /// nonblank save can replace unreadable contents after preserving them.
    pub fn open(path: PathBuf, cipher: C) -> Self {
        let (secrets, recovery_message) =
            match read_secrets(&path, &cipher).map_err(ReadSecretsError::into_io) {
                Ok(secrets) => (secrets, None),
                Err(error) => (
                    BTreeMap::new(),
                    Some(format!(
                        "Stored service keys could not be read on this account: {error}"
                    )),
                ),
            };
        Self {
            path,
            cipher,
            secrets,
            recovery_message,
        }
    }

    pub fn take_recovery_message(&mut self) -> Option<String> {
        self.recovery_message.take()
    }

    /// Stores a key, replacing any previous one for that provider. An empty or
    /// blank value removes it, which is what clearing the field in Settings
    /// means.
    pub fn set(&mut self, provider: &str, secret: &str) -> io::Result<()> {
        if secret.trim().is_empty() {
            return self.remove(provider);
        }
        let _write = STORE_WRITES
            .lock()
            .map_err(|_| io::Error::other("service key write lock is unavailable"))?;
        let (mut next, previous) = match read_secrets(&self.path, &self.cipher) {
            Ok(secrets) => (secrets, None),
            // Recover from a key-state error only if this store has no loaded
            // keys to lose. A later transient failure must leave a loaded store intact.
            Err(ReadSecretsError::Unreadable { ciphertext, error })
                if invalid_ciphertext(&error)
                    || (self.secrets.is_empty() && unavailable_user_key(&error)) =>
            {
                (BTreeMap::new(), Some(ciphertext))
            }
            Err(error) => return Err(error.into_io()),
        };
        next.insert(provider.to_owned(), secret.trim().to_owned());
        self.commit(next, previous.as_deref())
    }

    pub fn remove(&mut self, provider: &str) -> io::Result<()> {
        let _write = STORE_WRITES
            .lock()
            .map_err(|_| io::Error::other("service key write lock is unavailable"))?;
        let mut next = read_secrets(&self.path, &self.cipher).map_err(ReadSecretsError::into_io)?;
        if next.remove(provider).is_none() {
            self.secrets = next;
            return Ok(());
        }
        self.commit(next, None)
    }

    /// Writes first and adopts second.
    ///
    /// The other order produces two states nobody can explain: a key that
    /// works until the application restarts, and a key that was deleted but
    /// comes back after one.
    fn commit(
        &mut self,
        next: BTreeMap<String, String>,
        unreadable_predecessor: Option<&[u8]>,
    ) -> io::Result<()> {
        let backup = self.save(&next, unreadable_predecessor)?;
        self.secrets = next;
        self.recovery_message = backup.map(|path| {
            format!(
                "Previous service keys could not be read. The encrypted file was preserved as {}.",
                path.display(),
            )
        });
        Ok(())
    }

    #[must_use]
    pub fn has(&self, provider: &str) -> bool {
        self.secrets.contains_key(provider)
    }

    #[must_use]
    pub fn secret(&self, provider: &str) -> Option<&str> {
        self.secrets.get(provider).map(String::as_str)
    }

    /// What Settings may display: enough to recognise which key is stored,
    /// never enough to use it.
    #[must_use]
    pub fn hint(&self, provider: &str) -> Option<String> {
        let secret = self.secrets.get(provider)?;
        let visible: String = secret
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        // A key short enough for its tail to give it away is shown entirely
        // masked.
        if secret.chars().count() <= 8 {
            return Some("•".repeat(8));
        }
        Some(format!("••••{visible}"))
    }

    #[must_use]
    pub fn providers(&self) -> Vec<&str> {
        self.secrets.keys().map(String::as_str).collect()
    }

    fn save(
        &self,
        secrets: &BTreeMap<String, String>,
        unreadable_predecessor: Option<&[u8]>,
    ) -> io::Result<Option<PathBuf>> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        if secrets.is_empty() {
            // Nothing left to protect: remove the file rather than leave an
            // encrypted empty map behind.
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                result => result.map(|()| None),
            };
        }
        let plaintext = serde_json::to_vec(secrets).map_err(io::Error::other)?;
        let ciphertext = self.cipher.protect(&plaintext)?;
        // A key-state failure may affect more than the old blob. Verify that
        // the repaired store will be readable before replacing the active file.
        if unreadable_predecessor.is_some() && self.cipher.unprotect(&ciphertext)? != plaintext {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the replacement service key file could not be verified",
            ));
        }
        write_atomically(&self.path, &ciphertext, unreadable_predecessor)
    }
}

fn write_atomically(
    path: &Path,
    bytes: &[u8],
    unreadable_predecessor: Option<&[u8]>,
) -> io::Result<Option<PathBuf>> {
    let temporary = write_unique_sibling(path, "tmp", bytes)?;
    let result = (|| {
        let backup = if let Some(original) = unreadable_predecessor {
            let backup = write_unique_sibling(path, "unreadable", original)?;
            // A profile may have been restored while protection or backup was
            // running. Do not overwrite that newer file deliberately.
            if fs::read(path)? != original {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "service key document changed during recovery",
                ));
            }
            Some(backup)
        } else {
            None
        };
        fs::rename(&temporary, path)?;
        Ok(backup)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn write_unique_sibling(path: &Path, label: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let stem = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "service key file has no name")
    })?;
    loop {
        let id = NEXT_SIBLING_ID.fetch_add(1, Ordering::Relaxed);
        let mut filename = stem.to_os_string();
        filename.push(format!(".{label}-{}-{id}", std::process::id()));
        let sibling = path.with_file_name(filename);
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&sibling)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let persisted = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = persisted {
            let _ = fs::remove_file(&sibling);
            return Err(error);
        }
        return Ok(sibling);
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use tempfile::tempdir;

    use super::{CredentialStore, SecretCipher};

    /// Stands in for DPAPI: reversible, and different enough from the input
    /// that a test can tell ciphertext from plaintext.
    struct XorCipher;

    impl SecretCipher for XorCipher {
        fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
            Ok(plaintext.iter().map(|byte| byte ^ 0x5a).collect())
        }

        fn unprotect(&self, ciphertext: &[u8]) -> io::Result<Vec<u8>> {
            Ok(ciphertext.iter().map(|byte| byte ^ 0x5a).collect())
        }
    }

    struct BrokenCipher;

    impl SecretCipher for BrokenCipher {
        fn protect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
            Ok(vec![0])
        }

        fn unprotect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
            Err(io::Error::other("this blob belongs to another account"))
        }
    }

    #[test]
    fn a_key_survives_a_restart_and_never_touches_the_disk_in_the_clear() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");

        let mut store = CredentialStore::open(path.clone(), XorCipher);
        store.set("groq", "gsk_secret_value_1234").unwrap();

        let written = std::fs::read(&path).unwrap();
        assert!(
            !written.windows(9).any(|window| window == b"gsk_secre"),
            "the key must not be readable in the file"
        );

        let reopened = CredentialStore::open(path, XorCipher);
        assert_eq!(reopened.secret("groq"), Some("gsk_secret_value_1234"));
    }

    #[test]
    fn an_existing_credential_file_can_be_replaced_atomically() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let mut store = CredentialStore::open(path.clone(), XorCipher);

        store.set("groq", "first-secret-1234").unwrap();
        store.set("groq", "replacement-secret-5678").unwrap();

        let reopened = CredentialStore::open(path, XorCipher);
        assert_eq!(reopened.secret("groq"), Some("replacement-secret-5678"));
    }

    #[test]
    fn settings_can_show_which_key_is_stored_without_showing_the_key() {
        let directory = tempdir().unwrap();
        let mut store = CredentialStore::open(directory.path().join("c.dat"), XorCipher);
        store.set("groq", "gsk_long_secret_9876").unwrap();
        store.set("azure", "short").unwrap();

        assert_eq!(store.hint("groq").as_deref(), Some("••••9876"));
        assert_eq!(
            store.hint("azure").as_deref(),
            Some("••••••••"),
            "a short key would be given away by its tail"
        );
        assert_eq!(store.hint("deepgram"), None);
    }

    #[test]
    fn clearing_the_field_removes_the_key_and_finally_the_file() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let mut store = CredentialStore::open(path.clone(), XorCipher);

        store.set("groq", "gsk_value_abcdef").unwrap();
        assert!(path.exists());

        store.set("groq", "   ").unwrap();
        assert!(!store.has("groq"));
        assert!(
            !path.exists(),
            "no encrypted leftovers once nothing is kept"
        );
    }

    #[test]
    fn a_file_from_another_account_is_reported_rather_than_discarded() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        std::fs::write(&path, b"not decryptable here").unwrap();

        let mut store = CredentialStore::open(path.clone(), BrokenCipher);

        assert!(store.take_recovery_message().is_some());
        assert!(store.providers().is_empty());
        assert!(store.set("groq", "replacement").is_err());
        assert!(store.remove("groq").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"not decryptable here");
    }

    #[test]
    fn explicit_save_preserves_the_unreadable_ciphertext_and_can_be_repeated() {
        struct ForeignCipher;

        impl SecretCipher for ForeignCipher {
            fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
                XorCipher.protect(plaintext)
            }

            fn unprotect(&self, ciphertext: &[u8]) -> io::Result<Vec<u8>> {
                if ciphertext.starts_with(b"foreign fixture ") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "foreign test blob",
                    ));
                }
                XorCipher.unprotect(ciphertext)
            }
        }

        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let first = b"foreign fixture one";
        let second = b"foreign fixture two";
        std::fs::write(&path, first).unwrap();
        let mut store = CredentialStore::open(path.clone(), ForeignCipher);

        assert!(!store.has("provider"));
        assert!(store.remove("provider").is_err());
        assert!(store.set("provider", " ").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert!(unreadable_backups(directory.path()).is_empty());

        store.set("provider", "first-synthetic-key").unwrap();
        assert_eq!(store.secret("provider"), Some("first-synthetic-key"));
        assert!(store.take_recovery_message().is_some());
        assert_eq!(unreadable_backups(directory.path()), [first.to_vec()]);

        // Detect a new bad document even after this object opened successfully.
        std::fs::write(&path, second).unwrap();
        store.set("provider", "second-synthetic-key").unwrap();
        assert_eq!(
            CredentialStore::open(path, ForeignCipher).secret("provider"),
            Some("second-synthetic-key")
        );
        assert_eq!(
            unreadable_backups(directory.path()),
            [first.to_vec(), second.to_vec()]
        );
    }

    #[test]
    fn a_malformed_decrypted_document_is_backed_up_before_explicit_save() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let original = XorCipher.protect(b"not a provider map").unwrap();
        std::fs::write(&path, &original).unwrap();
        let mut store = CredentialStore::open(path.clone(), XorCipher);

        store.set("provider", "synthetic-key").unwrap();
        assert_eq!(unreadable_backups(directory.path()), [original]);
        assert_eq!(
            CredentialStore::open(path, XorCipher).secret("provider"),
            Some("synthetic-key")
        );
    }

    #[test]
    fn unavailable_protection_keeps_the_unreadable_file_in_place() {
        struct FailingProtection;

        impl SecretCipher for FailingProtection {
            fn protect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
                Err(io::Error::other("temporary protection failure"))
            }

            fn unprotect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
                Ok(b"malformed document".to_vec())
            }
        }

        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let original = b"opaque fixture bytes";
        std::fs::write(&path, original).unwrap();
        let mut store = CredentialStore::open(path.clone(), FailingProtection);

        assert!(store.set("provider", "synthetic-key").is_err());
        assert!(store.secret("provider").is_none());
        assert_eq!(std::fs::read(path).unwrap(), original);
        assert!(unreadable_backups(directory.path()).is_empty());
    }

    #[test]
    fn recovery_preserves_a_document_changed_since_the_failed_read() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let previous = b"old opaque fixture";
        let current = b"new opaque fixture";
        std::fs::write(&path, current).unwrap();

        let error = super::write_atomically(&path, b"staged blob", Some(previous)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::read(path).unwrap(), current);
        assert_eq!(unreadable_backups(directory.path()), [previous.to_vec()]);
    }

    #[cfg(windows)]
    #[test]
    fn an_explicit_save_can_recover_an_unavailable_user_key_without_losing_the_old_file() {
        use std::cell::Cell;

        use windows_sys::Win32::Foundation::NTE_BAD_KEY_STATE;

        struct KeyStateCipher(Cell<bool>);

        impl SecretCipher for KeyStateCipher {
            fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
                XorCipher.protect(plaintext)
            }

            fn unprotect(&self, ciphertext: &[u8]) -> io::Result<Vec<u8>> {
                if self.0.get() || ciphertext == b"foreign fixture" {
                    return Err(io::Error::from_raw_os_error(NTE_BAD_KEY_STATE));
                }
                XorCipher.unprotect(ciphertext)
            }
        }

        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.dat");
        let old = b"foreign fixture";
        std::fs::write(&path, old).unwrap();
        let mut store = CredentialStore::open(path.clone(), KeyStateCipher(Cell::new(false)));

        assert!(store.take_recovery_message().is_some());
        assert!(store.remove("provider").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old);

        // DPAPI can accept encryption while decryption is temporarily unavailable.
        store.cipher.0.set(true);
        assert!(store.set("provider", "replacement").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), old);
        assert!(unreadable_backups(directory.path()).is_empty());

        store.cipher.0.set(false);
        store.set("provider", "replacement").unwrap();
        assert_eq!(store.secret("provider"), Some("replacement"));
        assert!(store.take_recovery_message().is_some());
        assert_eq!(unreadable_backups(directory.path()), [old.to_vec()]);

        // A temporary failure after a successful load cannot reset other keys.
        let current = std::fs::read(&path).unwrap();
        store.cipher.0.set(true);
        assert!(store.set("another", "new").is_err());
        assert_eq!(store.secret("provider"), Some("replacement"));
        assert_eq!(std::fs::read(&path).unwrap(), current);
        assert_eq!(unreadable_backups(directory.path()), [old.to_vec()]);
    }

    #[cfg(windows)]
    #[test]
    fn raw_dpapi_errors_recover_only_data_specific_statuses() {
        use windows_sys::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, NTE_BAD_DATA,
            NTE_BAD_KEY_STATE,
        };

        for status in [ERROR_INVALID_DATA as i32, NTE_BAD_DATA] {
            assert!(super::invalid_ciphertext(&io::Error::from_raw_os_error(
                status
            )));
        }
        for status in [
            ERROR_ACCESS_DENIED as i32,
            ERROR_FILE_NOT_FOUND as i32,
            NTE_BAD_KEY_STATE,
        ] {
            assert!(!super::invalid_ciphertext(&io::Error::from_raw_os_error(
                status
            )));
        }
    }

    fn unreadable_backups(directory: &std::path::Path) -> Vec<Vec<u8>> {
        let mut backups: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".unreadable-"))
            .map(|entry| std::fs::read(entry.path()).unwrap())
            .collect();
        backups.sort();
        backups
    }

    #[test]
    fn only_a_missing_file_is_an_empty_store() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("missing.dat");
        let mut empty = CredentialStore::open(missing, XorCipher);
        assert!(empty.take_recovery_message().is_none());

        let not_a_file = directory.path().join("credentials.dat");
        std::fs::create_dir(&not_a_file).unwrap();
        let mut failed = CredentialStore::open(not_a_file.clone(), XorCipher);
        assert!(failed.take_recovery_message().is_some());
        assert!(failed.set("provider", "synthetic-key").is_err());
        assert!(failed.remove("provider").is_err());
        assert!(unreadable_backups(directory.path()).is_empty());
        assert!(
            not_a_file.is_dir(),
            "an I/O failure must not remove its source"
        );
    }

    #[test]
    fn a_key_that_could_not_be_written_is_not_pretended_to_be_stored() {
        struct FailingCipher;

        impl SecretCipher for FailingCipher {
            fn protect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
                Err(io::Error::other("the store is not writable"))
            }

            fn unprotect(&self, _: &[u8]) -> io::Result<Vec<u8>> {
                Ok(b"{}".to_vec())
            }
        }

        let directory = tempdir().unwrap();
        let mut store = CredentialStore::open(directory.path().join("c.dat"), FailingCipher);

        assert!(store.set("groq", "gsk_value_abcdef").is_err());
        assert!(
            !store.has("groq"),
            "a key that survives only until the next restart is worse than none"
        );
        assert_eq!(store.hint("groq"), None);
    }

    #[test]
    fn keys_are_stored_per_provider() {
        let directory = tempdir().unwrap();
        let mut store = CredentialStore::open(directory.path().join("c.dat"), XorCipher);

        store.set("groq", "one_key_value").unwrap();
        store.set("cloudflare", "another_key_value").unwrap();

        assert_eq!(store.providers(), ["cloudflare", "groq"]);
        assert_eq!(store.secret("groq"), Some("one_key_value"));
        assert!(store.has("cloudflare"));
    }
}
