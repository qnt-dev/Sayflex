//! Finds a newer SayFlex on GitHub and downloads its installer.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{
    ArtifactFetcher, DownloadProgress, HttpFetcher, ModelInstallError,
    artifact_verification::verify_file,
};

const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// More than ten times the size of today's installer.
const MAX_INSTALLER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppUpdate {
    pub version: String,
    pub bytes: u64,
    file_name: String,
    url: String,
    sha256: String,
}

pub struct UpdateFeed {
    latest: String,
    downloads: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

impl Default for UpdateFeed {
    fn default() -> Self {
        Self {
            latest: "https://api.github.com/repos/qnt-dev/Sayflex/releases/latest".to_owned(),
            downloads: "https://github.com/qnt-dev/Sayflex/releases/download/".to_owned(),
        }
    }
}

impl UpdateFeed {
    /// The latest release, if it is newer than `running`.
    pub fn newer_than(
        &self,
        running: &str,
        fetcher: &HttpFetcher,
    ) -> Result<Option<AppUpdate>, ModelInstallError> {
        let answer = fetcher.text(&self.latest, MAX_ANSWER_BYTES)?;
        let release: Release = serde_json::from_str(&answer)
            .map_err(|error| ModelInstallError::Download(format!("release list: {error}")))?;
        self.newer_release(running, release)
            .map_err(|reason| ModelInstallError::Download(format!("release list: {reason}")))
    }

    fn newer_release(
        &self,
        running: &str,
        release: Release,
    ) -> Result<Option<AppUpdate>, &'static str> {
        let version = release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name);
        let offered = numbers(version).ok_or("the version is not a number")?;
        let running = numbers(running).ok_or("this program has no version number")?;
        if release.draft || release.prerelease || offered <= running {
            return Ok(None);
        }
        let file_name = format!("SayFlex-{version}-win-x64-setup.exe");
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == file_name)
            .ok_or("the release has no installer")?;
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .filter(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .ok_or("the installer has no checksum")?
            .to_owned();
        if asset.size == 0 || asset.size > MAX_INSTALLER_BYTES {
            return Err("the size of the installer is wrong");
        }
        // GitHub writes the names of owner and project as it likes: "Sayflex" and
        // "SayFlex" are the same place.
        if !asset.browser_download_url.eq_ignore_ascii_case(&format!(
            "{}{}/{file_name}",
            self.downloads, release.tag_name
        )) {
            return Err("the installer is in another place");
        }
        Ok(Some(AppUpdate {
            version: version.to_owned(),
            bytes: asset.size,
            file_name,
            url: asset.browser_download_url,
            sha256,
        }))
    }
}

impl AppUpdate {
    /// Downloads the installer into `folder`, or finds it there. Everything
    /// else in the folder belongs to other versions and is deleted.
    pub fn download(
        &self,
        folder: &Path,
        fetcher: &HttpFetcher,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<PathBuf, ModelInstallError> {
        let installer = folder.join(&self.file_name);
        let partial = folder.join(format!("{}.partial", self.file_name));
        fs::create_dir_all(folder)?;
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            if path != installer && path != partial && path.is_file() {
                // An installer that is still open goes next time.
                let _ = fs::remove_file(path);
            }
        }
        if self.verify(&installer).is_ok() {
            return Ok(installer);
        }
        fetcher.fetch(&self.url, &partial, self.bytes, progress)?;
        if let Err(error) = self.verify(&partial) {
            // Wrong bytes would make every later attempt fail as well.
            let _ = fs::remove_file(&partial);
            return Err(error);
        }
        if installer.exists() {
            fs::remove_file(&installer)?;
        }
        fs::rename(&partial, &installer)?;
        Ok(installer)
    }

    /// The page that says what is new.
    #[must_use]
    pub fn notes_url(&self) -> String {
        format!(
            "https://github.com/qnt-dev/Sayflex/releases/tag/v{}",
            self.version
        )
    }

    /// For tests and the preview of the settings window.
    #[doc(hidden)]
    #[must_use]
    pub fn example(version: &str) -> Self {
        Self {
            version: version.to_owned(),
            bytes: 194_528_163,
            file_name: String::new(),
            url: String::new(),
            sha256: String::new(),
        }
    }

    /// Checks the size and the SHA-256 of a downloaded installer.
    pub fn verify(&self, installer: &Path) -> Result<(), ModelInstallError> {
        verify_file(&mut File::open(installer)?, self.bytes, &self.sha256).map(drop)
    }
}

/// Deletes the installers that have done their work: everything that is not
/// newer than the running program. A missing folder is fine.
pub fn remove_used_updates(folder: &Path, running: &str) -> io::Result<()> {
    let running = numbers(running);
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let mut result = Ok(());
    let mut empty = true;
    for entry in entries {
        let path = entry?.path();
        let waits = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.strip_suffix(".partial").unwrap_or(name))
            .and_then(|name| name.strip_prefix("SayFlex-"))
            .and_then(|name| name.strip_suffix("-win-x64-setup.exe"))
            .and_then(numbers)
            .is_some_and(|version| Some(version) > running);
        if waits {
            empty = false;
        } else if let Err(error) = fs::remove_file(&path) {
            // Setup may still hold its own file open.
            result = Err(error);
        }
    }
    if empty && result.is_ok() {
        fs::remove_dir(folder)?;
    }
    result
}

/// Exactly three plain numbers, as in 0.8.15.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|part| {
        part.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    });
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tempfile::tempdir;

    use super::{UpdateFeed, numbers, remove_used_updates};
    use crate::{HttpFetcher, ModelInstallError};

    const INSTALLER: &[u8] = b"pretend this is an installer";

    fn release(version: &str, base: &str, sha256: &str) -> serde_json::Value {
        let name = format!("SayFlex-{version}-win-x64-setup.exe");
        json!({
            "tag_name": format!("v{version}"),
            "draft": false,
            "prerelease": false,
            "body": "What is new",
            "assets": [
                {
                    "name": format!("{name}.sha256"),
                    "size": 98,
                    "digest": format!("sha256:{}", "0".repeat(64)),
                    "browser_download_url": format!("{base}v{version}/{name}.sha256"),
                },
                {
                    "name": name,
                    "size": INSTALLER.len(),
                    "digest": format!("sha256:{sha256}"),
                    "browser_download_url": format!("{base}v{version}/{name}"),
                },
            ],
        })
    }

    /// A release page and its downloads. Serves both on this computer.
    fn server(version: &'static str, body: &'static [u8]) -> UpdateFeed {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let downloads = format!("{root}/download/");
        let answer = release(
            version,
            &downloads,
            &format!("{:x}", Sha256::digest(INSTALLER)),
        )
        .to_string();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = String::new();
                let mut buffer = [0_u8; 2_048];
                while !request.contains("\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    request.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
                }
                let body = if request.starts_with("GET /latest ") {
                    answer.as_bytes()
                } else {
                    body
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            }
        });
        UpdateFeed {
            latest: format!("{root}/latest"),
            downloads,
        }
    }

    #[test]
    fn a_newer_release_is_found_downloaded_and_verified() {
        let feed = server("0.10.0", INSTALLER);
        let fetcher = HttpFetcher::allowing_plain_http("update-test").unwrap();
        // A text comparison would call 0.9.12 the newer one.
        let update = feed.newer_than("0.9.12", &fetcher).unwrap().unwrap();
        assert_eq!(update.version, "0.10.0");
        assert_eq!(feed.newer_than("0.10.0", &fetcher).unwrap(), None);
        assert_eq!(feed.newer_than("0.10.1", &fetcher).unwrap(), None);

        let directory = tempdir().unwrap();
        let folder = directory.path().join("updates");
        std::fs::create_dir(&folder).unwrap();
        let old = folder.join("SayFlex-0.9.0-win-x64-setup.exe");
        std::fs::write(&old, b"old").unwrap();
        let installer = update.download(&folder, &fetcher, &mut |_| {}).unwrap();
        assert_eq!(std::fs::read(&installer).unwrap(), INSTALLER);
        assert!(!old.exists());

        // The second download only checks what is there.
        let mut asked = false;
        update
            .download(&folder, &fetcher, &mut |_| asked = true)
            .unwrap();
        assert!(!asked);

        std::fs::write(&installer, b"PRETEND this is an installer").unwrap();
        assert!(update.verify(&installer).is_err());
        // A program that is still older keeps it for the next start.
        std::fs::write(folder.join("SayFlex-0.9.11-win-x64-setup.exe"), b"used").unwrap();
        std::fs::write(folder.join("notes.txt"), b"unknown").unwrap();
        remove_used_updates(&folder, "0.9.12").unwrap();
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        assert!(installer.exists());
        remove_used_updates(&folder, &update.version).unwrap();
        assert!(!folder.exists());
        remove_used_updates(&folder, &update.version).unwrap();
    }

    #[test]
    fn the_letter_case_of_the_project_in_a_download_address_does_not_matter() {
        let mut feed = server("1.0.0", INSTALLER);
        feed.downloads = feed.downloads.to_uppercase().replace("HTTP", "http");
        let fetcher = HttpFetcher::allowing_plain_http("update-test").unwrap();
        assert!(feed.newer_than("0.9.12", &fetcher).unwrap().is_some());
    }

    #[test]
    fn changed_bytes_never_become_an_installer() {
        let feed = server("1.0.0", b"PRETEND this is an installer");
        let fetcher = HttpFetcher::allowing_plain_http("update-test").unwrap();
        let update = feed.newer_than("0.9.12", &fetcher).unwrap().unwrap();
        let directory = tempdir().unwrap();
        let result = update.download(directory.path(), &fetcher, &mut |_| {});
        assert!(matches!(
            result,
            Err(ModelInstallError::ChecksumMismatch { .. })
        ));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_release_with_a_strange_installer_is_refused() {
        let feed = UpdateFeed::default();
        let base = "https://github.com/qnt-dev/Sayflex/releases/download/";
        let sha256 = "a".repeat(64);
        let check = |release: serde_json::Value| {
            feed.newer_release("0.8.15", serde_json::from_value(release).unwrap())
        };
        assert!(check(release("0.9.0", base, &sha256)).unwrap().is_some());
        for (place, value) in [
            (
                "/assets/1/browser_download_url",
                json!("https://example.com/setup.exe"),
            ),
            ("/assets/1/digest", json!(null)),
            ("/assets/1/digest", json!("sha256:short")),
            ("/assets/1/size", json!(0)),
            ("/assets/1/name", json!("other.exe")),
            ("/tag_name", json!("nightly")),
        ] {
            let mut changed = release("0.9.0", base, &sha256);
            *changed.pointer_mut(place).unwrap() = value;
            assert!(check(changed).is_err(), "{place}");
        }
        for hidden in ["draft", "prerelease"] {
            let mut changed = release("0.9.0", base, &sha256);
            changed[hidden] = json!(true);
            assert_eq!(check(changed).unwrap(), None);
        }
    }

    #[test]
    fn only_three_plain_numbers_are_a_version() {
        assert_eq!(numbers("0.8.15"), Some([0, 8, 15]));
        for wrong in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-rc1",
            "1..2",
            "+1.2.3",
        ] {
            assert_eq!(numbers(wrong), None, "{wrong}");
        }
    }

    /// Asks GitHub itself: `cargo test -p rust-model-manager -- --ignored real_feed`.
    #[test]
    #[ignore = "uses the network"]
    fn the_real_feed_offers_an_installer() {
        let fetcher = HttpFetcher::new("update-check").unwrap();
        let update = UpdateFeed::default()
            .newer_than("0.1.0", &fetcher)
            .unwrap()
            .unwrap();
        println!("{update:?}");
        assert!(
            UpdateFeed::default()
                .newer_than(&update.version, &fetcher)
                .unwrap()
                .is_none()
        );
    }
}
