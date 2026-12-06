//! The protocol contract, checked against the worker the product ships.
//!
//! The other cross-process test uses a stand-in worker to prove the transport
//! carries commands whole and in order. This one starts *this* binary — the
//! same executable the desktop spawns — and checks what it actually answers:
//! that it announces the protocol version both sides must agree on, that it
//! names a model from its own catalogue, that an unreadable command produces a
//! failure rather than silence or a crash, and that it exits when told to.
//!
//! It runs in the diagnostic mode that keeps the protocol and leaves out the
//! hardware, so it needs no microphone, no GPU and no downloaded model, and
//! belongs in the ordinary test run rather than in a manual checklist.

use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const WORKER: &str = env!("CARGO_BIN_EXE_sayflex-speech-worker");

struct Worker {
    child: Child,
    input: ChildStdin,
    output: Option<BufReader<ChildStdout>>,
    _data_directory: tempfile::TempDir,
}

impl Worker {
    fn start() -> Self {
        Self::start_in(
            tempfile::tempdir().expect("isolated worker data directory"),
            true,
        )
    }

    fn start_in(data_directory: tempfile::TempDir, smoke: bool) -> Self {
        let mut command = Command::new(WORKER);
        if smoke {
            command
                .arg("--protocol-smoke")
                .env("SAYFLEX_RUN_PROTOCOL_SMOKE", "1");
        }
        command
            .env("LOCALAPPDATA", data_directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command
            .spawn()
            .expect("the speech worker is built by cargo test");
        let input = child.stdin.take().expect("piped stdin");
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        Self {
            child,
            input,
            output: Some(output),
            _data_directory: data_directory,
        }
    }

    fn send_raw(&mut self, line: &str) {
        writeln!(self.input, "{line}").expect("the worker is reading its input");
    }

    fn send(&mut self, command: &serde_json::Value) {
        self.send_raw(&command.to_string());
    }

    fn next_event(&mut self) -> serde_json::Value {
        let mut line = String::new();
        self.output
            .as_mut()
            .expect("the worker has an output stream")
            .read_line(&mut line)
            .expect("the worker writes one JSON document per line");
        assert!(
            !line.is_empty(),
            "the worker closed its output unexpectedly"
        );
        serde_json::from_str(&line).expect("every line is a JSON document")
    }
}

#[cfg(windows)]
#[test]
fn the_normal_worker_reports_ready_before_model_io_and_recovers_after_file_unlock() {
    use std::{
        fs::{self, OpenOptions},
        os::windows::fs::OpenOptionsExt,
        path::Path,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use rust_app_core::product::{
        DATA_DIRECTORY_NAME, TEST_CHANNEL_MARKER, TEST_DATA_DIRECTORY_NAME,
    };

    let data_directory = tempfile::tempdir().unwrap();
    let profile = if Path::new(WORKER)
        .with_file_name(TEST_CHANNEL_MARKER)
        .is_file()
    {
        TEST_DATA_DIRECTORY_NAME
    } else {
        DATA_DIRECTORY_NAME
    };
    let models = data_directory.path().join(profile).join("models");
    fs::create_dir_all(&models).unwrap();
    let catalog = rust_model_manager::BuiltInCatalog::load().unwrap();
    let selected = catalog.default_model.clone();
    let fixture = models.join(&catalog.find(&selected).unwrap().artifact.file_name);
    let locked_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(&fixture)
        .unwrap();

    let job = rust_platform_windows::WorkerJob::new().unwrap();
    let mut worker = Worker::start_in(data_directory, false);
    job.assign(&worker.child).unwrap();
    let output = worker.output.take().unwrap();
    let (events, received) = mpsc::channel();
    thread::spawn(move || {
        for line in output.lines() {
            let event: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            if events.send(event).is_err() {
                break;
            }
        }
    });
    let wait_for = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let event = received
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("expected {expected}: {error}"));
            if event["type"] == expected {
                return event;
            }
            assert_ne!(
                event["type"], "model_inventory_failed",
                "unexpected inventory failure: {event}"
            );
        }
    };

    worker.send(&serde_json::json!({
        "type": "initialize",
        "payload": {
            "selected_model_id": selected,
            "output_mode": "original_language",
            "dictation_language": "auto",
            "history_enabled": false,
            "fast_release_previews": false,
            "prepare_local_model": false
        }
    }));
    let ready = wait_for("ready");
    assert_eq!(
        ready["payload"]["protocol_version"],
        rust_protocol::PROTOCOL_VERSION
    );
    wait_for("model_inventory_failed");
    drop(locked_file);

    worker.send(
        &serde_json::json!({ "type": "select_model", "payload": { "catalog_id": selected } }),
    );
    let inventory = wait_for("model_inventory");
    let selected_row = inventory["payload"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["catalog_id"] == selected.as_str())
        .expect("selected model stays in the inventory");
    assert_eq!(selected_row["installed"], false);
    worker.send(&serde_json::json!({ "type": "shutdown" }));
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_worker_announces_the_protocol_version_and_a_model_it_knows() {
    let mut worker = Worker::start();

    worker.send(&serde_json::json!({
        "type": "initialize",
        "payload": {
            "selected_model_id": "a-model-that-does-not-exist",
            "output_mode": "original_language",
            "dictation_language": "auto",
            "history_enabled": false,
            "fast_release_previews": true,
            "prepare_local_model": false
        }
    }));
    let event = worker.next_event();

    assert_eq!(event["type"], "ready");
    assert_eq!(
        event["payload"]["protocol_version"],
        rust_protocol::PROTOCOL_VERSION,
        "both sides must agree on this before anything else is exchanged"
    );
    let selected = event["payload"]["selected_model_id"]
        .as_str()
        .expect("a model is always named");
    let models = event["payload"]["models"]
        .as_array()
        .expect("the catalogue travels with the handshake");
    assert!(
        models.iter().any(|model| model["catalog_id"] == selected),
        "an unknown request falls back to a model the worker actually has"
    );
}

#[test]
fn an_unreadable_command_is_answered_rather_than_ignored() {
    let mut worker = Worker::start();

    worker.send_raw("{ this is not a command }");
    let event = worker.next_event();

    assert_eq!(event["type"], "failed");
    assert_eq!(event["payload"]["code"], "invalid_command");
    assert_eq!(
        event["payload"]["retryable"], false,
        "sending the same broken line again would not help"
    );

    // And the worker is still listening afterwards.
    worker.send(&serde_json::json!({
        "type": "initialize",
        "payload": {
            "selected_model_id": "whisper-large-v3-turbo",
            "output_mode": "original_language",
            "dictation_language": "auto",
            "history_enabled": false,
            "fast_release_previews": true,
            "prepare_local_model": false
        }
    }));
    assert_eq!(worker.next_event()["type"], "ready");
}

#[test]
fn shutdown_ends_the_process() {
    let mut worker = Worker::start();

    worker.send(&serde_json::json!({ "type": "shutdown" }));

    let status = worker.child.wait().expect("the worker exits on its own");
    assert!(
        status.success(),
        "a worker asked to stop exits cleanly, not by being killed"
    );
}

#[test]
fn a_diagnostic_mode_is_refused_without_its_opt_in() {
    // The mode is present in a release build, so what keeps it out of the
    // ordinary lifecycle is the explicit environment opt-in.
    let mut command = Command::new(WORKER);
    command
        .arg("--protocol-smoke")
        .env_remove("SAYFLEX_RUN_PROTOCOL_SMOKE");
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let output = command.output().expect("the worker runs");

    assert!(!output.status.success());
}
