//! Sending a request in a way that the user can stop at any moment.

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{Client, header::RETRY_AFTER, redirect::Policy};
use rust_protocol::TranslationFailureKind as Kind;
use serde_json::Value;
use tokio::runtime::{Builder, Runtime};

use crate::{
    Failure,
    request::{Plan, failure_of, refuses_a_setting},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Enough for the longest list of models. How much a stranger sends is not the
/// stranger's decision.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CANCEL_CHECK: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The user no longer waits. The connection is closed.
    Cancelled,
    Failed(Failure),
}

impl From<Failure> for Stopped {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

#[derive(Clone)]
pub struct Http {
    client: Client,
    runtime: Arc<Runtime>,
}

impl Http {
    pub fn new() -> Result<Self, String> {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect would carry the key and the text to another server.
            .redirect(Policy::none())
            .user_agent(format!(
                "{} rewriting",
                rust_app_core::product::USER_AGENT_PRODUCT
            ))
            .build()
            .map_err(|error| error.to_string())?;
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            runtime: Arc::new(runtime),
        })
    }

    /// The body of a successful answer.
    pub fn send(
        &self,
        plan: &Plan,
        budget: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String, Stopped> {
        let deadline = Instant::now() + budget;
        self.runtime.block_on(async {
            let (status, retry_after, body) =
                until(deadline, cancelled, self.exchange(plan, plan.body.as_ref())).await?;
            let (status, retry_after, body) = match &plan.plain_body {
                Some(plain) if refuses_a_setting(status, &body) => {
                    until(deadline, cancelled, self.exchange(plan, Some(plain))).await?
                }
                _ => (status, retry_after, body),
            };
            if (200..300).contains(&status) {
                return Ok(body);
            }
            Err(Stopped::Failed(Failure {
                retry_after,
                ..failure_of(status, &body)
            }))
        })
    }

    async fn exchange(
        &self,
        plan: &Plan,
        body: Option<&Value>,
    ) -> Result<(u16, Option<Duration>, String), Failure> {
        let mut request = match body {
            Some(body) => self
                .client
                .post(&plan.url)
                .header("content-type", "application/json")
                .body(body.to_string()),
            None => self.client.get(&plan.url),
        };
        for (name, value) in &plan.headers {
            request = request.header(*name, value);
        }
        let mut response = request.send().await.map_err(network_failure)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.trim().parse().ok())
            .map(Duration::from_secs);
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network_failure)? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Failure::new(Kind::Unavailable, "the answer is too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((
            status,
            retry_after,
            String::from_utf8_lossy(&bytes).into_owned(),
        ))
    }
}

/// Ends the exchange when the user stops waiting or the time is over.
async fn until<T>(
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
    exchange: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Stopped> {
    let stopped = async {
        loop {
            if cancelled() {
                return Stopped::Cancelled;
            }
            if Instant::now() >= deadline {
                return Failure::new(Kind::Timeout, "no answer in time").into();
            }
            tokio::time::sleep(CANCEL_CHECK).await;
        }
    };
    tokio::select! {
        biased;
        stopped = stopped => Err(stopped),
        answer = exchange => answer.map_err(Stopped::Failed),
    }
}

/// The words of the network library may contain the address, so only the class
/// of the fault is kept.
fn network_failure(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        Failure::new(Kind::Timeout, "the connection timed out")
    } else if error.is_builder() {
        // For example a key with a line break in it.
        Failure::new(Kind::Credential, "the key cannot be sent")
    } else if error.is_connect() {
        Failure::new(Kind::Unavailable, "no connection")
    } else {
        Failure::new(Kind::Unavailable, "the connection was lost")
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    use serde_json::json;

    use super::*;

    /// Answers one connection after another and hands back what was asked.
    fn server(answers: Vec<&'static str>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (sender, asked) = mpsc::channel();
        thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let expected = head
                        .split("content-length: ")
                        .nth(1)
                        .and_then(|rest| rest.lines().next()?.parse::<usize>().ok())
                        .unwrap_or(0);
                    if read == 0 || body.len() >= expected {
                        break;
                    }
                }
                let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
                if answer.is_empty() {
                    // Never answers.
                    thread::sleep(Duration::from_secs(5));
                } else {
                    let _ = stream.write_all(answer.as_bytes());
                }
            }
        });
        (address, asked)
    }

    fn plan(url: &str) -> Plan {
        Plan {
            url: url.to_owned(),
            headers: vec![("x-api-key", "the-key".to_owned())],
            body: Some(json!({ "effort": "low" })),
            plain_body: Some(json!({})),
        }
    }

    const LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn an_answer_is_read_and_an_error_is_explained() {
        let (address, asked) = server(vec![
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
            "HTTP/1.1 429 X\r\nretry-after: 7\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        ]);
        let http = Http::new().unwrap();
        assert_eq!(http.send(&plan(&address), LIMIT, &|| false).unwrap(), "ok");
        let request = asked.recv().unwrap();
        assert!(request.contains("x-api-key: the-key"));
        assert!(request.ends_with(r#"{"effort":"low"}"#));
        let Err(Stopped::Failed(failure)) = http.send(&plan(&address), LIMIT, &|| false) else {
            panic!("an error status is not an answer");
        };
        assert_eq!(failure.kind, Kind::RateLimited);
        assert_eq!(failure.retry_after, Some(Duration::from_secs(7)));
    }

    #[test]
    fn a_model_without_the_setting_is_asked_once_more_without_it() {
        let (address, asked) = server(vec![
            "HTTP/1.1 400 X\r\ncontent-length: 14\r\nconnection: close\r\n\r\nunknown effort",
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
        ]);
        let http = Http::new().unwrap();
        assert_eq!(http.send(&plan(&address), LIMIT, &|| false).unwrap(), "ok");
        asked.recv().unwrap();
        assert!(asked.recv().unwrap().ends_with("{}"));
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let (address, asked) = server(vec![
            "HTTP/1.1 302 X\r\nlocation: /elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
        ]);
        let http = Http::new().unwrap();
        assert!(matches!(
            http.send(&plan(&address), LIMIT, &|| false),
            Err(Stopped::Failed(failure)) if failure.kind == Kind::Misconfigured
        ));
        asked.recv().unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn waiting_ends_with_the_user_and_with_the_time() {
        let http = Http::new().unwrap();
        let (address, asked) = server(vec![""]);
        let started = Instant::now();
        let stopped = http.send(&plan(&address), LIMIT, &|| asked.try_recv().is_ok());
        assert_eq!(stopped, Err(Stopped::Cancelled));
        let (address, _asked) = server(vec![""]);
        let stopped = http.send(&plan(&address), Duration::from_millis(200), &|| false);
        assert!(matches!(stopped, Err(Stopped::Failed(f)) if f.kind == Kind::Timeout));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
