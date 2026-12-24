use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{ArtifactFetcher, DownloadProgress, InstallPhase, ModelInstallError};
use reqwest::{
    Client, StatusCode,
    header::{RANGE, USER_AGENT},
};
use tokio::runtime::Runtime;

/// Attempts in a row without new data before a download gives up.
const MAX_ATTEMPTS: u32 = 6;
/// Doubles after each of them. Together the pauses take half a minute, enough
/// for a network that reconnects.
const RETRY_DELAY: Duration = Duration::from_secs(1);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TEXT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Stops an installation that is already running.
///
/// A download of several gigabytes owns its thread for minutes. Without this
/// the only ways out were waiting for it or killing the process, and a command
/// asking it to stop could not even be read.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Clears the flag before starting new work. A token that stays set would
    /// cancel the next installation as well.
    pub fn reset(&self) {
        self.0.store(false, Ordering::Release);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Streams a verified artifact over HTTPS, resuming a partial file when the
/// server supports ranges.
pub struct HttpFetcher {
    client: Client,
    runtime: Runtime,
    user_agent: String,
    cancellation: CancelToken,
    https_only: bool,
    retry_delay: Duration,
}

enum AttemptError {
    /// The next attempt may succeed.
    Retry(String),
    Fatal(ModelInstallError),
}

impl From<ModelInstallError> for AttemptError {
    fn from(error: ModelInstallError) -> Self {
        Self::Fatal(error)
    }
}

impl From<io::Error> for AttemptError {
    fn from(error: io::Error) -> Self {
        Self::Fatal(error.into())
    }
}

impl From<reqwest::Error> for AttemptError {
    fn from(error: reqwest::Error) -> Self {
        Self::Retry(error.to_string())
    }
}

impl HttpFetcher {
    /// Requires HTTPS for the initial URL and every redirect.
    pub fn https_only(component: &str) -> Result<Self, ModelInstallError> {
        Self::build(component, true)
    }

    /// `component` names the caller in the user agent, so a server log can tell
    /// a speech model download from a translation pack download.
    ///
    /// Every download requires HTTPS, for the first URL and each redirect. The
    /// SHA-256 pins protect the bytes; HTTPS also keeps which model a user
    /// fetches off the network path.
    pub fn new(component: &str) -> Result<Self, ModelInstallError> {
        Self::build(component, true)
    }

    /// Plain HTTP, for a test server on the loopback interface only.
    #[cfg(test)]
    pub(crate) fn allowing_plain_http(component: &str) -> Result<Self, ModelInstallError> {
        Ok(Self {
            retry_delay: Duration::from_millis(1),
            ..Self::build(component, false)?
        })
    }

    fn build(component: &str, https_only: bool) -> Result<Self, ModelInstallError> {
        let client = Client::builder()
            .https_only(https_only)
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(60 * 60 * 6))
            .build()
            .map_err(|error| ModelInstallError::Download(error.to_string()))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| ModelInstallError::Download(error.to_string()))?;
        Ok(Self {
            client,
            runtime,
            user_agent: format!("{} {component}", rust_app_core::product::USER_AGENT_PRODUCT),
            cancellation: CancelToken::default(),
            https_only,
            retry_delay: RETRY_DELAY,
        })
    }

    /// Uses a handle that another thread holds already.
    #[must_use]
    pub fn cancelled_by(self, cancellation: CancelToken) -> Self {
        Self {
            cancellation,
            ..self
        }
    }

    /// Handle used by another thread to stop an installation in flight.
    #[must_use]
    pub fn cancellation(&self) -> CancelToken {
        self.cancellation.clone()
    }
}

impl ArtifactFetcher for HttpFetcher {
    fn fetch(
        &self,
        url: &str,
        destination: &Path,
        expected_bytes: u64,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<(), ModelInstallError> {
        if self.https_only && reqwest::Url::parse(url).map_or(true, |url| url.scheme() != "https") {
            return Err(ModelInstallError::Download(
                "this component requires HTTPS".into(),
            ));
        }
        let downloaded = || destination.metadata().map_or(0, |metadata| metadata.len());
        // A partial file that is too long starts over.
        let mut furthest = Some(downloaded())
            .filter(|length| *length <= expected_bytes)
            .unwrap_or_default();
        let mut attempts = 0;
        loop {
            if self.cancellation.is_cancelled() {
                return Err(ModelInstallError::Cancelled);
            }
            let error = match self.fetch_attempt(url, destination, expected_bytes, progress) {
                Ok(()) => return Ok(()),
                Err(AttemptError::Retry(error)) => error,
                Err(AttemptError::Fatal(error)) => return Err(error),
            };
            // A server without range support starts from zero every time. Only
            // data beyond the furthest point counts, or that would never end.
            let received = downloaded();
            if received > furthest {
                furthest = received;
                attempts = 0;
            }
            attempts += 1;
            if attempts == MAX_ATTEMPTS {
                return Err(ModelInstallError::Download(error));
            }
            self.runtime.block_on(async {
                tokio::select! {
                    () = tokio::time::sleep(self.retry_delay * 2_u32.pow(attempts - 1)) => Ok(()),
                    () = wait_until_cancelled(&self.cancellation) => {
                        Err(ModelInstallError::Cancelled)
                    }
                }
            })?;
        }
    }
}

impl HttpFetcher {
    /// A short text answer, in one attempt.
    pub(crate) fn text(&self, url: &str, max_bytes: usize) -> Result<String, ModelInstallError> {
        let request = self
            .client
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .timeout(TEXT_TIMEOUT);
        let answer = async {
            let mut response = request.send().await?.error_for_status()?;
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                body.extend_from_slice(&chunk);
                if body.len() > max_bytes {
                    return Ok(None);
                }
            }
            Ok::<_, reqwest::Error>(Some(body))
        };
        let body = self
            .runtime
            .block_on(answer)
            .map_err(|error| ModelInstallError::Download(error.to_string()))?
            .ok_or_else(|| ModelInstallError::Download("the answer is too long".into()))?;
        String::from_utf8(body).map_err(|error| ModelInstallError::Download(error.to_string()))
    }

    fn fetch_attempt(
        &self,
        url: &str,
        destination: &Path,
        expected_bytes: u64,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<(), AttemptError> {
        let mut offset = destination.metadata().map_or(0, |metadata| metadata.len());
        if offset == expected_bytes {
            return Ok(());
        }
        if offset > expected_bytes {
            File::create(destination)?;
            offset = 0;
        }

        let mut request = self.client.get(url).header(USER_AGENT, &self.user_agent);
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let mut response = self.runtime.block_on(async {
            tokio::select! {
                response = request.send() => response.map_err(AttemptError::from),
                () = wait_until_cancelled(&self.cancellation) => {
                    Err(ModelInstallError::Cancelled.into())
                }
            }
        })?;

        let status = response.status();
        if !status.is_success() {
            let error = format!("server returned {status}");
            return Err(match status {
                StatusCode::NOT_FOUND | StatusCode::GONE => {
                    ModelInstallError::Download(error).into()
                }
                StatusCode::RANGE_NOT_SATISFIABLE => {
                    // The partial file belongs to some other version.
                    File::create(destination)?;
                    AttemptError::Retry(error)
                }
                _ => AttemptError::Retry(error),
            });
        }

        let resumed = offset > 0 && status == StatusCode::PARTIAL_CONTENT;
        if offset > 0 && !resumed {
            offset = 0;
        }
        let mut file = if resumed {
            OpenOptions::new().append(true).open(destination)?
        } else {
            File::create(destination)?
        };
        let mut received = offset;
        progress(DownloadProgress {
            phase: InstallPhase::Downloading,
            bytes_received: received,
            total_bytes: expected_bytes,
        });
        loop {
            let chunk = self.runtime.block_on(async {
                tokio::select! {
                    chunk = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, response.chunk()) => {
                        match chunk {
                            Ok(chunk) => chunk.map_err(AttemptError::from),
                            Err(_) => Err(AttemptError::Retry(format!(
                                "download received no data for {} seconds",
                                DOWNLOAD_IDLE_TIMEOUT.as_secs()
                            ))),
                        }
                    }
                    () = wait_until_cancelled(&self.cancellation) => {
                        Err(ModelInstallError::Cancelled.into())
                    }
                }
            })?;
            let Some(chunk) = chunk else {
                break;
            };
            file.write_all(&chunk)?;
            received = received.saturating_add(chunk.len() as u64);
            if received > expected_bytes {
                return Err(ModelInstallError::SizeMismatch {
                    expected: expected_bytes,
                    actual: received,
                }
                .into());
            }
            progress(DownloadProgress {
                phase: InstallPhase::Downloading,
                bytes_received: received,
                total_bytes: expected_bytes,
            });
        }
        file.flush()?;
        if received != expected_bytes {
            return Err(AttemptError::Retry(format!(
                "connection ended after {received} of {expected_bytes} bytes"
            )));
        }
        Ok(())
    }
}

async fn wait_until_cancelled(cancellation: &CancelToken) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex, mpsc},
        thread,
        time::Duration,
    };

    use tempfile::tempdir;

    use super::HttpFetcher;
    use crate::{ArtifactFetcher, ModelInstallError};

    #[test]
    fn https_only_fetcher_rejects_http_even_when_a_partial_file_is_complete() {
        let directory = tempdir().unwrap();
        let destination = directory.path().join("complete.bin");
        std::fs::write(&destination, b"complete").unwrap();
        let fetcher = HttpFetcher::https_only("cuda-runtime-test").unwrap();
        let result = fetcher.fetch(
            "http://127.0.0.1:9/runtime.zip",
            &destination,
            8,
            &mut |_| {},
        );
        assert!(
            matches!(result, Err(ModelInstallError::Download(message)) if message.contains("HTTPS"))
        );
    }

    #[test]
    fn every_fetcher_rejects_plain_http() {
        let directory = tempdir().unwrap();
        let fetcher = HttpFetcher::new("model-test").unwrap();
        let result = fetcher.fetch(
            "http://127.0.0.1:9/model.bin",
            &directory.path().join("model.bin"),
            8,
            &mut |_| {},
        );
        assert!(
            matches!(result, Err(ModelInstallError::Download(message)) if message.contains("HTTPS"))
        );
    }

    /// Serves `body` one connection at a time. `answer` gets the number of the
    /// request and its `Range` start, and returns the status line with the
    /// bytes to send before the connection drops.
    fn serve(
        answer: impl Fn(usize, usize) -> (&'static str, Vec<u8>) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<usize>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/model", listener.local_addr().unwrap());
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ranges);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = String::new();
                let mut buffer = [0_u8; 2_048];
                while !request.contains("\r\n\r\n") {
                    let read = stream.read(&mut buffer).unwrap();
                    request.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
                }
                let start = request
                    .to_ascii_lowercase()
                    .split_once("range: bytes=")
                    .map_or(0, |(_, range)| {
                        range.split_once('-').unwrap().0.parse().unwrap()
                    });
                let number = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(start);
                    seen.len()
                };
                let (status, bytes) = answer(number, start);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(&bytes);
            }
        });
        (url, ranges)
    }

    fn fetch(url: &str, destination: &std::path::Path) -> Result<(), ModelInstallError> {
        HttpFetcher::allowing_plain_http("retry-test")
            .unwrap()
            .fetch(url, destination, 20, &mut |_| {})
    }

    #[test]
    fn a_download_that_keeps_moving_outlasts_any_number_of_dropped_connections() {
        let body: Vec<u8> = (0..20).collect();
        let expected = body.clone();
        let (url, ranges) =
            serve(move |_, start| ("206 Partial Content", body[start..=start].to_vec()));
        let directory = tempdir().unwrap();
        let destination = directory.path().join("model.bin");

        fetch(&url, &destination).unwrap();

        assert_eq!(std::fs::read(destination).unwrap(), expected);
        assert_eq!(*ranges.lock().unwrap(), (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn a_download_without_new_data_ends_and_keeps_the_partial_file() {
        let (url, ranges) = serve(|number, _| {
            if number == 1 {
                ("200 OK", vec![7; 5])
            } else {
                ("503 Service Unavailable", Vec::new())
            }
        });
        let directory = tempdir().unwrap();
        let destination = directory.path().join("model.bin");

        let result = fetch(&url, &destination);

        assert!(matches!(result, Err(ModelInstallError::Download(_))));
        assert_eq!(std::fs::read(destination).unwrap(), [7; 5]);
        // The first attempt brought data, so the count starts with it.
        assert_eq!(*ranges.lock().unwrap(), [0, 5, 5, 5, 5, 5]);
    }

    #[test]
    fn a_server_without_ranges_cannot_restart_a_download_forever() {
        let (url, ranges) = serve(|_, _| ("200 OK", vec![7; 5]));
        let directory = tempdir().unwrap();

        let result = fetch(&url, &directory.path().join("model.bin"));

        assert!(matches!(result, Err(ModelInstallError::Download(_))));
        assert_eq!(ranges.lock().unwrap().len(), 6);
    }

    #[test]
    fn a_missing_file_is_reported_at_once() {
        let (url, ranges) = serve(|_, _| ("404 Not Found", Vec::new()));
        let directory = tempdir().unwrap();

        let result = fetch(&url, &directory.path().join("model.bin"));

        assert!(
            matches!(result, Err(ModelInstallError::Download(message)) if message.contains("404"))
        );
        assert_eq!(ranges.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_partial_file_that_the_server_rejects_is_downloaded_again() {
        let (url, ranges) = serve(|_, start| {
            if start > 0 {
                ("416 Range Not Satisfiable", Vec::new())
            } else {
                ("200 OK", vec![7; 20])
            }
        });
        let directory = tempdir().unwrap();
        let destination = directory.path().join("model.bin");
        std::fs::write(&destination, [1; 9]).unwrap();

        // The fixture announces 1000 bytes, so the connection ends early, but
        // the next attempt finds the complete file.
        fetch(&url, &destination).unwrap();

        assert_eq!(std::fs::read(destination).unwrap(), [7; 20]);
        assert_eq!(*ranges.lock().unwrap(), [9, 0]);
    }

    #[test]
    fn cancellation_interrupts_a_stalled_response_body() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (headers_sent, headers_received) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2_048];
            let _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n")
                .unwrap();
            stream.flush().unwrap();
            headers_sent.send(()).unwrap();
            thread::sleep(Duration::from_secs(5));
        });

        let fetcher = HttpFetcher::allowing_plain_http("cancel-test").unwrap();
        let cancellation = fetcher.cancellation();
        let directory = tempdir().unwrap();
        let destination = directory.path().join("partial.bin");
        let (result_sent, result_received) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let result = fetcher.fetch(
                &format!("http://{address}/model"),
                &destination,
                10,
                &mut |_| {},
            );
            result_sent.send(result).unwrap();
        });

        headers_received
            .recv_timeout(Duration::from_secs(1))
            .expect("server response headers");
        cancellation.cancel();
        let result = result_received
            .recv_timeout(Duration::from_secs(1))
            .expect("cancelled download must not wait for the network timeout");
        assert!(matches!(result, Err(ModelInstallError::Cancelled)));
    }
}
