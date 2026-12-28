use std::{
    collections::HashMap,
    io::{Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use rust_cloud_speech::{Chain, HttpExecutor, ProviderEntry, ProviderId, Router};
use rust_protocol::{
    DictationLanguage, SessionId, SpeechOutputMode, SpeechWorkerEvent, TranslationFailureKind,
};

use super::{NetworkJob, SpeechActivity, TranscriptionCommand};
use crate::{
    audio::RecordedAudio,
    history_actor::HistoryCommand,
    inference::InferenceHandle,
    transcription_mailbox::{MailboxItem, TranscriptionMailbox},
};

fn job() -> (
    NetworkJob,
    mpsc::Receiver<SpeechWorkerEvent>,
    mpsc::Receiver<HistoryCommand>,
) {
    let (events, received_events) = mpsc::channel();
    let (history, received_history) = mpsc::channel();
    let inference = InferenceHandle::start(events.clone(), history.clone()).unwrap();
    let session_id = SessionId::new();
    inference.begin_session(session_id);
    let (results, _) = mpsc::channel();
    (
        NetworkJob {
            router: Router::new(Chain::new(Vec::new())),
            revision: 0,
            secrets: HashMap::new(),
            executor: None,
            recording: RecordedAudio {
                session_id,
                samples: vec![0.0; 160],
                sample_rate_hz: 16_000,
                duration_ms: 10,
                source_start_sample: 0,
                source_total_samples: 160,
            },
            output_mode: SpeechOutputMode::OriginalLanguage,
            audio_finalize_ms: 0,
            release_started: Instant::now(),
            language: DictationLanguage::Auto,
            vocabulary: None,
            events,
            history,
            cancelled: inference.cancellations(),
            inference,
            results,
            routing: None,
        },
        received_events,
        received_history,
    )
}

fn provider_listener(job: &mut NetworkJob, local_enabled: bool) -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    job.recording.samples = vec![0.1; 3_200];
    job.recording.source_total_samples = job.recording.samples.len();
    job.recording.duration_ms = 200;
    let mut provider = ProviderEntry::new(ProviderId::GROQ, true);
    provider.endpoint = Some(format!("http://{}", listener.local_addr().unwrap()));
    let mut entries = vec![provider];
    if local_enabled {
        entries.push(ProviderEntry::new(ProviderId::LOCAL, true));
    }
    job.router = Router::new(Chain::new(entries));
    job.secrets
        .insert(ProviderId::GROQ.into(), "fixture-key".into());
    job.executor = Some(HttpExecutor::new(Duration::from_secs(2)).unwrap());
    listener
}

fn verified_speech_fixture(audio: &[f32]) -> SpeechActivity {
    assert_eq!(audio.len(), 3_200);
    assert!(audio.iter().any(|&sample| sample != 0.0));
    SpeechActivity::Detected
}

fn expect_local_decode_without_progress(
    events: &mpsc::Receiver<SpeechWorkerEvent>,
    session_id: SessionId,
) {
    for event in [
        SpeechWorkerEvent::LocalInferenceQueued { session_id },
        SpeechWorkerEvent::LocalInferenceStarted { session_id },
        SpeechWorkerEvent::LocalInferenceFinished { session_id },
    ] {
        assert_eq!(events.recv_timeout(Duration::from_secs(2)).unwrap(), event);
    }
}

// Inject the VAD verdict and use a loopback response to exercise the real
// router, publication gate, inference owner and HTTP response parser.
fn provider_response(
    job: &mut NetworkJob,
    status: u16,
    body: &'static str,
    before_response: impl FnOnce() + Send + 'static,
) -> thread::JoinHandle<()> {
    provider_reply(job, status, "", body, before_response)
}

/// `headers` are whole lines, each with its line end.
fn provider_reply(
    job: &mut NetworkJob,
    status: u16,
    headers: &'static str,
    body: &'static str,
    before_response: impl FnOnce() + Send + 'static,
) -> thread::JoinHandle<()> {
    let listener = provider_listener(job, false);
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        let (mut socket, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "the router did not request the fixture"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("fixture listener failed: {error}"),
            }
        };
        // Windows inherits nonblocking mode from the listening socket.
        // The response fixture uses blocking reads with the timeout below.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = socket.read(&mut chunk).unwrap();
            assert_ne!(read, 0);
            request.extend_from_slice(&chunk[..read]);
            let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length: ")
                        .map(|value| value.parse().unwrap())
                })
                .unwrap();
            if request.len() >= header_end + 4 + length {
                break;
            }
        }
        before_response();
        write!(socket, "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len()).unwrap();
    })
}

#[test]
fn cloud_success_releases_session_so_memory_unload_is_available() {
    let (mut job, events, _) = job();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.json");
    let actor = crate::history_actor::start(path.clone(), job.events.clone()).unwrap();
    job.history = actor.commands();
    let inference = job.inference.clone();
    let server = provider_response(&mut job, 200, r#"{"text":"completed fixture"}"#, || {});
    job.run(verified_speech_fixture);
    server.join().unwrap();
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        SpeechWorkerEvent::TranscribedRemotely { .. }
    ));
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        SpeechWorkerEvent::Completed { .. }
    ));
    actor.shutdown_and_join().unwrap();
    assert_eq!(
        crate::history::HistoryStore::open(path).unwrap().latest(1)[0]
            .transcript
            .text,
        "completed fixture"
    );
    assert!(
        !inference.has_active_session(),
        "a completed cloud dictation must not keep model_busy set"
    );
    assert_eq!(inference.unload_model_if_and_wait("fixture").unwrap(), None);
    inference.shutdown();
}

#[test]
fn cloud_rejects_silence_without_contacting_the_provider() {
    let (mut job, events, _) = job();
    let listener = provider_listener(&mut job, false);
    job.recording.samples.fill(0.0);
    let inference = job.inference.clone();

    job.run(|_| panic!("digital silence does not require the VAD model"));

    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(1)).unwrap(),
        SpeechWorkerEvent::Failed { message, .. } if message == "no speech was recognized"
    ));
    assert!(!inference.has_active_work());
    inference.shutdown();
}

#[test]
fn unavailable_vad_never_contacts_the_cloud_only_provider() {
    let (mut job, events, _) = job();
    let listener = provider_listener(&mut job, false);
    let inference = job.inference.clone();
    let session_id = job.recording.session_id;

    job.run(|_| SpeechActivity::Unavailable);

    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(1)).unwrap(),
        SpeechWorkerEvent::Failed { session_id: Some(id), code, retryable: true, .. }
            if id == session_id && code == "speech_vad_unavailable"
    ));
    assert!(!inference.has_active_work());
    inference.shutdown();
}

#[test]
fn unavailable_vad_hands_the_original_recording_to_an_enabled_local_route() {
    let (mut job, events, _) = job();
    let listener = provider_listener(&mut job, true);
    // The local path expects the original source range, not the 16 kHz copy.
    job.recording.sample_rate_hz = 48_000;
    job.recording.samples.resize(9_600, 0.1);
    job.recording.source_total_samples = job.recording.samples.len();
    let inference = job.inference.clone();
    let session_id = job.recording.session_id;

    job.run(|audio| {
        assert_eq!(audio.len(), 3_200);
        SpeechActivity::Unavailable
    });

    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    expect_local_decode_without_progress(&events, session_id);
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(2)).unwrap(),
        SpeechWorkerEvent::Failed { session_id: Some(id), code, message, .. }
            if id == session_id && code == "transcription" && message == "the speech model is not prepared"
    ));
    inference.shutdown();
}

#[test]
fn cloud_no_speech_releases_session() {
    let (mut job, events, _) = job();
    let inference = job.inference.clone();
    let server = provider_response(&mut job, 200, r#"{"text":""}"#, || {});
    job.run(verified_speech_fixture);
    server.join().unwrap();
    assert!(events.try_iter().any(
        |event| matches!(event, SpeechWorkerEvent::Failed { code, .. } if code == "no_speech")
    ));
    assert!(!inference.has_active_session());
    inference.shutdown();
}

#[test]
fn cloud_exhaustion_releases_session() {
    let (mut job, events, _) = job();
    let inference = job.inference.clone();
    let server = provider_response(&mut job, 503, r#"{"error":"fixture unavailable"}"#, || {});
    job.run(verified_speech_fixture);
    server.join().unwrap();
    assert!(events.try_iter().any(|event| matches!(event, SpeechWorkerEvent::Failed { code, .. } if code == "transcription_failed")));
    assert!(!inference.has_active_session());
    inference.shutdown();
}

#[test]
fn a_used_up_limit_is_reported_with_its_service_time_and_rest() {
    let (mut job, events, _) = job();
    let inference = job.inference.clone();
    let (routing, routed) = TranscriptionMailbox::bounded(4);
    let (results, ledgers) = mpsc::channel();
    job.routing = Some(routing);
    job.results = results;
    let server = provider_reply(
        &mut job,
        429,
        "Retry-After: 864\r\nx-ratelimit-limit-requests: 100\r\n\
         x-ratelimit-remaining-requests: 0\r\nx-ratelimit-reset-requests: 24h0m0s\r\n",
        r#"{"error":{"message":"Rate limit reached in organization `org_1`"}}"#,
        || {},
    );
    let chain = job.router.chain().clone();
    job.run(verified_speech_fixture);
    server.join().unwrap();

    let attempts = events
        .try_iter()
        .find_map(|event| match event {
            SpeechWorkerEvent::Failed { code, attempts, .. } if code == "transcription_failed" => {
                Some(attempts)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].provider_id, "groq");
    assert_eq!(attempts[0].kind, TranslationFailureKind::QuotaExhausted);
    assert_eq!(attempts[0].retry_after_ms, Some(864_000));

    // The routing thread takes over the ledger and tells the desktop at once.
    let ledger = ledgers.try_recv().unwrap().ledger;
    let status = &chain.status(&ledger, Instant::now(), |_| true)[0];
    assert_eq!(status.allowance.unwrap().limit, 100);
    assert!(matches!(
        routed.recv_next(),
        Some(MailboxItem::Control(TranscriptionCommand::ReportStatus))
    ));
    inference.shutdown();
}

#[test]
fn a_service_without_a_key_is_named_although_nobody_asked_it() {
    let (mut job, events, _) = job();
    let inference = job.inference.clone();
    let listener = provider_listener(&mut job, false);
    job.secrets.clear();

    job.run(verified_speech_fixture);

    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(events.try_iter().any(|event| matches!(
        event,
        SpeechWorkerEvent::Failed { attempts, .. }
            if attempts.len() == 1
                && attempts[0].provider_id == "groq"
                && attempts[0].kind == TranslationFailureKind::Misconfigured
    )));
    inference.shutdown();
}

#[test]
fn cancellation_before_network_execution_releases_session() {
    let (job, events, _) = job();
    let inference = job.inference.clone();
    job.cancelled.cancel(job.recording.session_id);
    job.run(|_| panic!("a cancelled recording must not be checked"));
    assert!(matches!(
        events.try_recv(),
        Ok(SpeechWorkerEvent::Cancelled { .. })
    ));
    assert!(!inference.has_active_session());
    inference.shutdown();
}

#[test]
fn cancellation_during_network_execution_releases_session_without_history() {
    let (mut job, events, history) = job();
    let inference = job.inference.clone();
    let cancellations = job.cancelled.clone();
    let session_id = job.recording.session_id;
    let server = provider_response(&mut job, 200, r#"{"text":"late fixture"}"#, move || {
        cancellations.cancel(session_id)
    });
    job.run(verified_speech_fixture);
    server.join().unwrap();
    assert!(matches!(
        events.try_recv(),
        Ok(SpeechWorkerEvent::Cancelled { .. })
    ));
    assert!(history.try_recv().is_err());
    assert!(!inference.has_active_session());
    inference.shutdown();
}

#[test]
fn cloud_completion_preserves_a_newer_active_session() {
    let (mut job, _, _) = job();
    let inference = job.inference.clone();
    let newer_inference = inference.clone();
    let newer = SessionId::new();
    let server = provider_response(&mut job, 200, r#"{"text":"old fixture"}"#, move || {
        newer_inference.begin_session(newer)
    });
    job.run(verified_speech_fixture);
    server.join().unwrap();
    assert!(inference.has_active_session());
    inference.cancel_session(newer);
    assert!(
        !inference.has_active_session(),
        "the active session must still be the newer one"
    );
    inference.shutdown();
}

#[test]
fn missing_network_client_releases_session_when_local_is_disabled() {
    let (job, events, _) = job();
    let inference = job.inference.clone();
    job.run(|_| panic!("without a network client, the VAD gate is unnecessary"));
    assert!(matches!(
        events.try_recv(),
        Ok(SpeechWorkerEvent::Failed { .. })
    ));
    assert!(!inference.has_active_session());
    inference.shutdown();
}

#[test]
fn local_fallback_preserves_a_newer_active_session() {
    let (mut job, events, _) = job();
    job.router = Router::new(Chain::new(vec![ProviderEntry::new(
        ProviderId::LOCAL,
        true,
    )]));
    let inference = job.inference.clone();
    let older = job.recording.session_id;
    let newer = SessionId::new();
    inference.begin_session(newer);
    job.run(|_| panic!("the local handoff does not need a cloud VAD verdict"));
    assert!(
        inference.has_active_session(),
        "handing an older cloud request to local inference must not release newer capture"
    );
    expect_local_decode_without_progress(&events, older);
    let event = events.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        matches!(event, SpeechWorkerEvent::Failed { session_id: Some(session_id), .. } if session_id == older),
        "the local inference owner must publish the terminal result"
    );
    inference.cancel_session(newer);
    assert!(!inference.has_active_session());
    inference.shutdown();
}
