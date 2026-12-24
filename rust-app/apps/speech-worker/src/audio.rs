use std::{
    mem,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rtrb::{Consumer, Producer, RingBuffer};
use rust_protocol::{AUDIO_SPECTRUM_BANDS, SessionId, SpeechWorkerEvent};

use crate::WorkerInput;

const AUDIO_RING_SECONDS: usize = 8;
const CAPTURE_RESERVE_SECONDS: usize = 15;
const MAX_CAPTURE_SECONDS: usize = 5 * 60;
pub(crate) const RECORDING_IS_ACTIVE: &str = "another recording is already active";
pub(crate) const MIN_AUDIO_MS: u64 = 180;
const LEVEL_INTERVAL: Duration = Duration::from_millis(32);
const CAPTURE_DRAIN_INTERVAL: Duration = Duration::from_millis(10);
const CAPTURE_CALLBACK_STALL: Duration = Duration::from_secs(3);
const SPECTRUM_WINDOW_SAMPLES: usize = 1_024;
const SPECTRUM_MIN_FREQUENCY_HZ: f32 = 80.0;
const SPECTRUM_MAX_FREQUENCY_HZ: f32 = 8_000.0;
const POST_RELEASE_AUDIO_MS: u64 = 60;
const SAFE_PRE_RELEASE_SILENCE_MS: u64 = 100;
const POST_RELEASE_TIMEOUT: Duration = Duration::from_millis(140);
const AUDIBLE_SAMPLE_FLOOR: f32 = 0.0005;
/// A pause before the first word is shorter than this, a muted microphone
/// stays silent for the whole recording.
const SILENT_MICROPHONE_AFTER_MS: u64 = 3_000;
/// A finished recording shorter than this says nothing about the microphone.
const SILENT_RECORDING_MIN_MS: u64 = 700;
/// Longest wait for a replaced stream to let go of its audio client.
const STREAM_RELEASE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct RecordedAudio {
    pub session_id: SessionId,
    pub samples: Vec<f32>,
    pub sample_rate_hz: u32,
    /// Absolute source position represented by `samples[0]`.
    pub source_start_sample: usize,
    /// Absolute end of this recording or of the source prefix in a preview.
    pub source_total_samples: usize,
    /// Duration of the complete recording at snapshot time, not merely the
    /// duration of `samples`.
    pub duration_ms: u64,
}

impl RecordedAudio {
    #[must_use]
    pub fn segment_duration_ms(&self) -> u64 {
        self.samples.len() as u64 * 1000 / u64::from(self.sample_rate_hz.max(1))
    }

    #[must_use]
    pub fn segment_from_absolute(&self, source_start_sample: usize) -> Option<Self> {
        if source_start_sample < self.source_start_sample
            || source_start_sample > self.source_total_samples
        {
            return None;
        }
        let local_start = source_start_sample - self.source_start_sample;
        Some(Self {
            session_id: self.session_id,
            samples: self.samples.get(local_start..)?.to_vec(),
            sample_rate_hz: self.sample_rate_hz,
            source_start_sample,
            source_total_samples: self.source_total_samples,
            duration_ms: self.duration_ms,
        })
    }
}

#[derive(Clone)]
pub struct AudioSnapshotSource {
    /// The recorder may replace its capture pipeline when the Windows default
    /// input device changes. Speculation keeps this handle for the lifetime of
    /// the worker, so it must resolve the current pipeline at each snapshot
    /// rather than retaining the sender that happened to exist at startup.
    commands: Arc<RwLock<Option<Sender<CaptureCommand>>>>,
}

impl AudioSnapshotSource {
    pub fn snapshot_from(
        &self,
        session_id: SessionId,
        source_start_sample: usize,
        max_segment_duration_ms: u64,
        cap_to_window: bool,
        already_previewed_through: Option<usize>,
    ) -> Option<RecordedAudio> {
        let (reply, response) = mpsc::sync_channel(1);
        let commands = self.commands.read().ok()?.clone()?;
        commands
            .send(CaptureCommand::Snapshot {
                session_id,
                source_start_sample,
                max_segment_duration_ms,
                cap_to_window,
                already_previewed_through,
                reply,
            })
            .ok()?;
        response
            .recv_timeout(Duration::from_millis(80))
            .ok()
            .flatten()
    }
}

struct ActiveCapture {
    session_id: SessionId,
    samples: Vec<f32>,
    spectrum: SpectrumAnalyzer,
    last_level_report: Instant,
    peak_since_report: f32,
    callback_progress: Option<CallbackProgress>,
    silence: SilenceWatch,
}

/// Notices a microphone that is open but delivers nothing: muted by a switch,
/// turned down to zero, or simply not the one the user speaks into.
#[derive(Default)]
struct SilenceWatch {
    heard: bool,
    reported: bool,
}

impl SilenceWatch {
    /// `Some(true)` when the microphone turns out to be silent, `Some(false)`
    /// when it recovers after that.
    fn observe(&mut self, peak: f32, captured_ms: u64) -> Option<bool> {
        if self.heard {
            return None;
        }
        if peak >= AUDIBLE_SAMPLE_FLOOR {
            self.heard = true;
            return self.reported.then_some(false);
        }
        if self.reported || captured_ms < SILENT_MICROPHONE_AFTER_MS {
            return None;
        }
        self.reported = true;
        Some(true)
    }

    /// The last look at a recording that ends now.
    fn finish(&mut self, peak: f32, captured_ms: u64) -> Option<bool> {
        let silent = !self.heard
            && !self.reported
            && peak < AUDIBLE_SAMPLE_FLOOR
            && captured_ms >= SILENT_RECORDING_MIN_MS;
        self.reported |= silent;
        silent.then_some(true)
    }
}

struct CallbackProgress {
    samples: u64,
    last_advance: Instant,
}

impl CallbackProgress {
    fn is_stalled(&mut self, samples: u64, now: Instant) -> bool {
        if samples != self.samples {
            self.samples = samples;
            self.last_advance = now;
        }
        now.saturating_duration_since(self.last_advance) >= CAPTURE_CALLBACK_STALL
    }
}

impl ActiveCapture {
    fn captured_ms(&self, sample_rate_hz: u32) -> u64 {
        self.samples.len() as u64 * 1_000 / u64::from(sample_rate_hz.max(1))
    }

    fn finish(self, sample_rate_hz: u32) -> RecordedAudio {
        let source_total_samples = self.samples.len();
        let duration_ms = source_total_samples as u64 * 1000 / u64::from(sample_rate_hz.max(1));
        RecordedAudio {
            session_id: self.session_id,
            source_start_sample: 0,
            source_total_samples,
            samples: self.samples,
            sample_rate_hz,
            duration_ms,
        }
    }
}

#[derive(Debug)]
enum CaptureDrainOutcome {
    Active,
    LimitReached { recording: RecordedAudio },
}

pub(crate) enum RecordingStop {
    Limit,
    Interrupted,
}

struct SpectrumAnalyzer {
    samples: [f32; SPECTRUM_WINDOW_SAMPLES],
    next: usize,
    filled: usize,
}

impl SpectrumAnalyzer {
    fn new() -> Self {
        Self {
            samples: [0.0; SPECTRUM_WINDOW_SAMPLES],
            next: 0,
            filled: 0,
        }
    }

    fn push(&mut self, sample: f32) {
        self.samples[self.next] = sample;
        self.next = (self.next + 1) % SPECTRUM_WINDOW_SAMPLES;
        self.filled = (self.filled + 1).min(SPECTRUM_WINDOW_SAMPLES);
    }

    fn normalized_bands(&self, sample_rate_hz: u32, peak: f32) -> Vec<f32> {
        if self.filled < SPECTRUM_WINDOW_SAMPLES || sample_rate_hz == 0 || peak <= f32::EPSILON {
            return vec![0.0; AUDIO_SPECTRUM_BANDS];
        }

        let sample_rate = sample_rate_hz as f32;
        let window = spectrum_hann_window();
        let mut magnitudes = Vec::with_capacity(AUDIO_SPECTRUM_BANDS);
        for band in 0..AUDIO_SPECTRUM_BANDS {
            let frequency = spectrum_band_frequency(band, sample_rate_hz);
            let angular_frequency = std::f32::consts::TAU * frequency / sample_rate;
            let coefficient = 2.0 * angular_frequency.cos();
            let mut previous = 0.0_f32;
            let mut previous_previous = 0.0_f32;
            for (offset, window_weight) in window.iter().enumerate() {
                let sample_index = (self.next + offset) % SPECTRUM_WINDOW_SAMPLES;
                let state = (self.samples[sample_index] * window_weight) + coefficient * previous
                    - previous_previous;
                previous_previous = previous;
                previous = state;
            }
            let power = previous.mul_add(
                previous,
                previous_previous.mul_add(
                    previous_previous,
                    -(coefficient * previous * previous_previous),
                ),
            );
            let amplitude = power.max(0.0).sqrt() / (SPECTRUM_WINDOW_SAMPLES as f32 * 0.5);
            magnitudes.push(amplitude);
        }

        let frame_max = magnitudes.iter().copied().fold(0.0_f32, f32::max);
        if frame_max <= f32::EPSILON {
            return vec![0.0; AUDIO_SPECTRUM_BANDS];
        }
        let voice_energy = (peak.clamp(0.0, 1.0).sqrt() * 2.35).clamp(0.0, 1.0);
        let noise_floor = frame_max * 0.025;
        magnitudes
            .into_iter()
            .map(|magnitude| {
                if magnitude <= noise_floor {
                    0.0
                } else {
                    ((magnitude / frame_max).powf(0.62) * voice_energy).clamp(0.0, 1.0)
                }
            })
            .collect()
    }
}

fn spectrum_band_frequency(band: usize, sample_rate_hz: u32) -> f32 {
    let highest_frequency = SPECTRUM_MAX_FREQUENCY_HZ.min(sample_rate_hz as f32 * 0.45);
    let frequency_ratio = highest_frequency / SPECTRUM_MIN_FREQUENCY_HZ;
    let position = band.min(AUDIO_SPECTRUM_BANDS - 1) as f32 / (AUDIO_SPECTRUM_BANDS - 1) as f32;
    SPECTRUM_MIN_FREQUENCY_HZ * frequency_ratio.powf(position)
}

fn spectrum_hann_window() -> &'static [f32; SPECTRUM_WINDOW_SAMPLES] {
    static WINDOW: OnceLock<[f32; SPECTRUM_WINDOW_SAMPLES]> = OnceLock::new();
    WINDOW.get_or_init(|| {
        std::array::from_fn(|index| {
            let phase = std::f32::consts::TAU * index as f32 / (SPECTRUM_WINDOW_SAMPLES - 1) as f32;
            0.5 - 0.5 * phase.cos()
        })
    })
}

struct CaptureCounters {
    faulted: AtomicBool,
    dropped_samples: AtomicU64,
    callback_samples: AtomicU64,
    last_audible_sample: AtomicU64,
}

enum CaptureCommand {
    Begin {
        session_id: SessionId,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Started {
        session_id: SessionId,
    },
    End {
        session_id: SessionId,
        reply: mpsc::SyncSender<Result<Option<RecordedAudio>, String>>,
    },
    Cancel {
        session_id: SessionId,
        reply: mpsc::SyncSender<bool>,
    },
    Snapshot {
        session_id: SessionId,
        source_start_sample: usize,
        max_segment_duration_ms: u64,
        cap_to_window: bool,
        already_previewed_through: Option<usize>,
        reply: mpsc::SyncSender<Option<RecordedAudio>>,
    },
    Shutdown,
}

pub struct AudioRecorder {
    pipeline: Option<CapturePipeline>,
    snapshot_commands: Arc<RwLock<Option<Sender<CaptureCommand>>>>,
    events: Sender<SpeechWorkerEvent>,
    worker_inputs: Sender<WorkerInput>,
}

struct CapturePipeline {
    stream: Arc<Mutex<Stream>>,
    commands: Sender<CaptureCommand>,
    counters: Arc<CaptureCounters>,
    sample_rate_hz: u32,
    device_id: String,
    /// Disconnects once the consumer thread has dropped its share of `stream`.
    released: Option<Receiver<()>>,
}

impl AudioRecorder {
    pub(crate) fn new(
        events: Sender<SpeechWorkerEvent>,
        worker_inputs: Sender<WorkerInput>,
    ) -> Self {
        Self {
            pipeline: None,
            snapshot_commands: Arc::new(RwLock::new(None)),
            events,
            worker_inputs,
        }
    }

    pub fn snapshot_source(&self) -> AudioSnapshotSource {
        AudioSnapshotSource {
            commands: Arc::clone(&self.snapshot_commands),
        }
    }

    /// Rebinds capture when the Windows default microphone changed or the
    /// current stream reported a device fault.
    ///
    /// CPAL streams are bound to the endpoint they were created from. Keeping
    /// one for the whole process means changing the system default can leave
    /// SayFlex recording the old endpoint indefinitely, even when that stream
    /// remains technically alive. Checking at the start of a dictation keeps
    /// the idle path free and adds no work to the real-time callback.
    fn refresh_default_device(&mut self) -> Result<()> {
        // A faulted stream still owns the audio client of the endpoint Windows
        // took away. Let go of it before asking for a new one: while it was kept,
        // every later dictation failed until SayFlex was restarted.
        if self
            .pipeline
            .as_ref()
            .is_some_and(|pipeline| pipeline.counters.faulted.load(Ordering::Acquire))
        {
            self.release_pipeline()?;
        }
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .context("no default microphone is available")?;
        let endpoint_id = device
            .id()
            .context("could not identify the default microphone")?;
        let default_id = endpoint_id.to_string();
        if self.pipeline.as_ref().is_some_and(|pipeline| {
            !capture_pipeline_needs_replacement(
                &pipeline.device_id,
                Some(&default_id),
                pipeline.counters.faulted.load(Ordering::Acquire),
            )
        }) {
            return Ok(());
        }
        self.release_pipeline()?;

        let open = |device| {
            CapturePipeline::open_device(
                device,
                default_id.clone(),
                self.events.clone(),
                self.worker_inputs.clone(),
            )
        };
        let replacement = open_with_fallback(
            || open(device),
            || {
                open(
                    host.device_by_id(&endpoint_id)
                        .context("the default microphone disappeared while opening it")?,
                )
            },
        )?;
        *self
            .snapshot_commands
            .write()
            .map_err(|_| anyhow::anyhow!("microphone snapshot route is unavailable"))? =
            Some(replacement.commands.clone());
        self.pipeline = Some(replacement);
        Ok(())
    }

    fn release_pipeline(&mut self) -> Result<()> {
        let Some(pipeline) = self.pipeline.take() else {
            return Ok(());
        };
        *self
            .snapshot_commands
            .write()
            .map_err(|_| anyhow::anyhow!("microphone snapshot route is unavailable"))? = None;
        pipeline.release();
        Ok(())
    }

    pub fn begin(&mut self, session_id: SessionId) -> Result<()> {
        self.refresh_default_device()?;
        self.pipeline
            .as_ref()
            .context("microphone is unavailable")?
            .begin(session_id)
    }

    pub fn end(&self, session_id: SessionId) -> Result<Option<RecordedAudio>> {
        self.pipeline
            .as_ref()
            .context("microphone is unavailable")?
            .end(session_id)
    }

    pub fn cancel(&self, session_id: SessionId) {
        if let Some(pipeline) = &self.pipeline {
            pipeline.cancel(session_id);
        }
    }
}

impl CapturePipeline {
    fn open_device(
        device: cpal::Device,
        device_id: String,
        events: Sender<SpeechWorkerEvent>,
        worker_inputs: Sender<WorkerInput>,
    ) -> Result<Self> {
        let supported = device
            .default_input_config()
            .context("could not read the default microphone format")?;
        let sample_rate_hz = supported.sample_rate();
        let microphone = device
            .description()
            .map(|description| description.name().to_owned())
            .unwrap_or_default();
        let channels = usize::from(supported.channels().max(1));
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();

        let ring_capacity = sample_rate_hz as usize * AUDIO_RING_SECONDS;
        let (producer, consumer) = RingBuffer::<f32>::new(ring_capacity);
        let counters = Arc::new(CaptureCounters {
            faulted: AtomicBool::new(false),
            dropped_samples: AtomicU64::new(0),
            callback_samples: AtomicU64::new(0),
            last_audible_sample: AtomicU64::new(0),
        });
        let stream = match sample_format {
            SampleFormat::F32 => {
                build_stream::<f32>(&device, &config, channels, producer, Arc::clone(&counters))?
            }
            SampleFormat::I16 => {
                build_stream::<i16>(&device, &config, channels, producer, Arc::clone(&counters))?
            }
            SampleFormat::I32 => {
                build_stream::<i32>(&device, &config, channels, producer, Arc::clone(&counters))?
            }
            SampleFormat::U16 => {
                build_stream::<u16>(&device, &config, channels, producer, Arc::clone(&counters))?
            }
            other => bail!("unsupported microphone sample format: {other}"),
        };
        let stream = Arc::new(Mutex::new(stream));
        let (commands, command_receiver) = mpsc::channel();
        let consumer_counters = Arc::clone(&counters);
        let consumer_stream = Arc::clone(&stream);
        let (release_guard, released) = mpsc::channel();
        thread::Builder::new()
            .name("speech-audio-consumer".to_owned())
            .spawn(move || {
                let _release_guard: Sender<()> = release_guard;
                capture_loop(
                    consumer,
                    command_receiver,
                    events,
                    consumer_counters,
                    consumer_stream,
                    worker_inputs,
                    &CaptureSource {
                        sample_rate_hz,
                        microphone,
                    },
                );
            })?;
        Ok(Self {
            stream,
            commands,
            counters,
            sample_rate_hz,
            device_id,
            released: Some(released),
        })
    }

    /// Closes the stream and waits until its audio client is really gone.
    ///
    /// The consumer thread shares ownership of the stream, so dropping the
    /// pipeline alone would let the old client outlive the call.
    fn release(mut self) {
        let released = self.released.take();
        drop(self);
        if let Some(released) = released
            && released.recv_timeout(STREAM_RELEASE_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("the previous microphone stream is still closing");
        }
    }

    fn begin(&self, session_id: SessionId) -> Result<()> {
        let (reply, response) = mpsc::sync_channel(1);
        self.commands
            .send(CaptureCommand::Begin { session_id, reply })
            .context("audio capture worker stopped")?;
        response
            .recv()
            .context("audio capture worker did not acknowledge begin")?
            .map_err(anyhow::Error::msg)?;
        // Release the stream lock before cancel(), which pauses the same stream.
        let play_result = recover_stream(&self.stream).play();
        if let Err(error) = play_result {
            self.counters.faulted.store(true, Ordering::Release);
            let _ = self.cancel(session_id);
            return Err(error).context("could not start microphone capture");
        }
        if let Err(error) = self.commands.send(CaptureCommand::Started { session_id }) {
            self.counters.faulted.store(true, Ordering::Release);
            let _ = recover_stream(&self.stream).pause();
            return Err(error).context("audio capture worker stopped");
        }
        Ok(())
    }

    fn end(&self, session_id: SessionId) -> Result<Option<RecordedAudio>> {
        if !self.counters.faulted.load(Ordering::Acquire) {
            self.wait_for_post_release_audio();
        }
        // A disconnected device may refuse to pause even though we have valid audio.
        if let Err(error) = recover_stream(&self.stream).pause() {
            self.counters.faulted.store(true, Ordering::Release);
            eprintln!("could not stop microphone capture for session {session_id}: {error}");
        }
        let (reply, response) = mpsc::sync_channel(1);
        self.commands
            .send(CaptureCommand::End { session_id, reply })
            .context("audio capture worker stopped")?;
        response
            .recv()
            .context("audio capture worker did not finalize audio")?
            .map_err(anyhow::Error::msg)
    }

    fn wait_for_post_release_audio(&self) {
        let released_at = self.counters.callback_samples.load(Ordering::Acquire);
        let last_audible = self.counters.last_audible_sample.load(Ordering::Acquire);
        let target = post_release_target_sample(released_at, last_audible, self.sample_rate_hz);
        let deadline = Instant::now() + POST_RELEASE_TIMEOUT;
        while self.counters.callback_samples.load(Ordering::Acquire) < target
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn cancel(&self, session_id: SessionId) -> bool {
        if recover_stream(&self.stream).pause().is_err() {
            self.counters.faulted.store(true, Ordering::Release);
        }
        let (reply, response) = mpsc::sync_channel(1);
        if self
            .commands
            .send(CaptureCommand::Cancel { session_id, reply })
            .is_err()
        {
            return false;
        }
        response.recv().unwrap_or(false)
    }
}

impl Drop for CapturePipeline {
    fn drop(&mut self) {
        let _ = recover_stream(&self.stream).pause();
        let _ = self.commands.send(CaptureCommand::Shutdown);
    }
}

fn recover_stream(stream: &Mutex<Stream>) -> std::sync::MutexGuard<'_, Stream> {
    stream
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    mut producer: Producer<f32>,
    counters: Arc<CaptureCounters>,
) -> Result<Stream>
where
    T: Sample + SizedSample,
    f32: FromSample<T>,
{
    let error_counters = Arc::clone(&counters);
    device
        .build_input_stream(
            *config,
            move |input: &[T], _| {
                // This callback is real-time sensitive: no locks, allocation, filesystem, or IPC.
                // Stereo downmixing is bounded arithmetic and the preallocated SPSC queue is
                // wait-free. The consumer owns all growing buffers and UI event publication.
                let callback_start = counters.callback_samples.load(Ordering::Relaxed);
                let mut frame_count = 0_u64;
                let mut peak = 0.0_f32;
                for frame in input.chunks(channels) {
                    let mono = frame.iter().copied().map(f32::from_sample).sum::<f32>()
                        / frame.len().max(1) as f32;
                    peak = peak.max(mono.abs());
                    if producer.push(mono.clamp(-1.0, 1.0)).is_err() {
                        counters.dropped_samples.fetch_add(1, Ordering::Relaxed);
                    }
                    frame_count += 1;
                }
                let callback_end = callback_start.saturating_add(frame_count);
                if peak >= AUDIBLE_SAMPLE_FLOOR {
                    counters
                        .last_audible_sample
                        .store(callback_end, Ordering::Relaxed);
                }
                // Release-publish the corresponding audio and activity counters as
                // one completed callback batch.
                counters
                    .callback_samples
                    .store(callback_end, Ordering::Release);
            },
            move |error| {
                if !ends_the_stream(error.kind()) {
                    eprintln!("microphone stream continues after a notice: {error}");
                    return;
                }
                if !error_counters.faulted.swap(true, Ordering::AcqRel) {
                    eprintln!("microphone stream failed: {error}");
                }
            },
            None,
        )
        .context("could not create microphone stream")
}

/// CPAL reports notices through the error callback too. After a change of the
/// default microphone the stream goes on, and the next dictation opens the new
/// one. A stream that does go quiet is caught by the stall guard.
const fn ends_the_stream(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied
    )
}

/// Opens the default microphone, or the same endpoint directly when Windows
/// refuses the default-device route.
///
/// CPAL activates the default device and a specific endpoint through different
/// Windows calls. After a device loss the first one can keep failing for the
/// life of the process although the microphone itself is available.
fn open_with_fallback<T>(
    default_route: impl FnOnce() -> Result<T>,
    endpoint_route: impl FnOnce() -> Result<T>,
) -> Result<T> {
    default_route().or_else(|error| {
        eprintln!("default microphone route failed, opening its endpoint directly: {error:#}");
        endpoint_route()
    })
}

fn capture_pipeline_needs_replacement(
    opened_device_id: &str,
    default_device_id: Option<&str>,
    stream_faulted: bool,
) -> bool {
    stream_faulted || default_device_id != Some(opened_device_id)
}

fn post_release_target_sample(released_at: u64, last_audible: u64, sample_rate_hz: u32) -> u64 {
    let safe_silence_samples =
        u64::from(sample_rate_hz).saturating_mul(SAFE_PRE_RELEASE_SILENCE_MS) / 1_000;
    if released_at.saturating_sub(last_audible) >= safe_silence_samples {
        return released_at;
    }
    released_at
        .saturating_add(u64::from(sample_rate_hz).saturating_mul(POST_RELEASE_AUDIO_MS) / 1_000)
}

/// The open microphone as the capture thread knows it.
struct CaptureSource {
    sample_rate_hz: u32,
    microphone: String,
}

fn capture_loop(
    mut consumer: Consumer<f32>,
    commands: Receiver<CaptureCommand>,
    events: Sender<SpeechWorkerEvent>,
    counters: Arc<CaptureCounters>,
    stream: Arc<Mutex<Stream>>,
    worker_inputs: Sender<WorkerInput>,
    source: &CaptureSource,
) {
    let sample_rate_hz = source.sample_rate_hz;
    let microphone = source.microphone.as_str();
    let mut active: Option<ActiveCapture> = None;
    let mut automatically_finished = None;
    let pause_capture = |session_id| {
        if let Err(error) = recover_stream(&stream).pause() {
            counters.faulted.store(true, Ordering::Release);
            eprintln!("could not stop microphone capture for session {session_id}: {error}");
        }
    };
    loop {
        // Windows delivers microphone audio in 10 ms periods and the ring holds
        // 8 s, so draining once per period loses nothing. Polling every 2 ms
        // woke this thread 500 times a second during every recording.
        let command = if active.is_some() {
            commands.recv_timeout(CAPTURE_DRAIN_INTERVAL)
        } else {
            commands
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        let finished = match drain_audio(
            &mut consumer,
            &mut active,
            &events,
            sample_rate_hz,
            microphone,
        ) {
            CaptureDrainOutcome::LimitReached { recording } => {
                pause_capture(recording.session_id);
                Some((recording, RecordingStop::Limit))
            }
            CaptureDrainOutcome::Active => {
                let callbacks_stalled = active
                    .as_mut()
                    .and_then(|capture| capture.callback_progress.as_mut())
                    .is_some_and(|progress| {
                        progress.is_stalled(
                            counters.callback_samples.load(Ordering::Acquire),
                            Instant::now(),
                        )
                    });
                if callbacks_stalled {
                    counters.faulted.store(true, Ordering::Release);
                    eprintln!("microphone stream stopped delivering audio samples");
                }
                if counters.faulted.load(Ordering::Acquire) {
                    active.take().map(|capture| {
                        let session_id = capture.session_id;
                        let recording = finish_interrupted_capture(
                            capture,
                            &mut consumer,
                            sample_rate_hz,
                            || pause_capture(session_id),
                        );
                        (recording, RecordingStop::Interrupted)
                    })
                } else {
                    None
                }
            }
        };
        if let Some((recording, reason)) = finished {
            drain_discard(&mut consumer);
            report_dropped_samples(&counters, recording.session_id);
            automatically_finished = Some(recording.session_id);
            let _ = worker_inputs.send(WorkerInput::CaptureFinished { recording, reason });
        }
        match command {
            Ok(CaptureCommand::Begin { session_id, reply }) => {
                drain_discard(&mut consumer);
                counters.dropped_samples.store(0, Ordering::Release);
                if active.is_some() {
                    let _ = reply.send(Err(RECORDING_IS_ACTIVE.to_owned()));
                    continue;
                }
                automatically_finished = None;
                active = Some(ActiveCapture {
                    session_id,
                    samples: Vec::with_capacity(sample_rate_hz as usize * CAPTURE_RESERVE_SECONDS),
                    spectrum: SpectrumAnalyzer::new(),
                    last_level_report: Instant::now() - LEVEL_INTERVAL,
                    peak_since_report: 0.0,
                    callback_progress: None,
                    silence: SilenceWatch::default(),
                });
                let _ = reply.send(Ok(()));
            }
            Ok(CaptureCommand::Started { session_id }) => {
                if let Some(capture) = active
                    .as_mut()
                    .filter(|capture| capture.session_id == session_id)
                {
                    capture.callback_progress = Some(CallbackProgress {
                        samples: counters.callback_samples.load(Ordering::Acquire),
                        last_advance: Instant::now(),
                    });
                }
            }
            Ok(CaptureCommand::End { session_id, reply }) => {
                let result = if automatically_finished == Some(session_id) {
                    // The worker loop will consume the recording already in its inbox.
                    Ok(None)
                } else {
                    if let Some(capture) = active
                        .as_mut()
                        .filter(|capture| capture.session_id == session_id)
                    {
                        let captured_ms = capture.captured_ms(sample_rate_hz);
                        let signal = capture
                            .silence
                            .finish(capture.peak_since_report, captured_ms);
                        report_microphone_signal(&events, session_id, signal, microphone);
                    }
                    let result = finish_capture(&mut active, session_id, sample_rate_hz);
                    report_dropped_samples(&counters, session_id);
                    result.map(Some)
                };
                let _ = reply.send(result);
            }
            Ok(CaptureCommand::Cancel { session_id, reply }) => {
                let cancelled = active
                    .as_ref()
                    .is_some_and(|capture| capture.session_id == session_id);
                if cancelled {
                    active = None;
                    drain_discard(&mut consumer);
                }
                let _ = reply.send(cancelled);
            }
            Ok(CaptureCommand::Snapshot {
                session_id,
                source_start_sample,
                max_segment_duration_ms,
                cap_to_window,
                already_previewed_through,
                reply,
            }) => {
                let snapshot = active
                    .as_ref()
                    .filter(|capture| capture.session_id == session_id)
                    .and_then(|capture| {
                        snapshot_audio(
                            capture,
                            sample_rate_hz,
                            source_start_sample,
                            max_segment_duration_ms,
                            cap_to_window,
                            already_previewed_through,
                        )
                    });
                let _ = reply.send(snapshot);
            }
            Ok(CaptureCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn max_capture_samples(sample_rate_hz: u32) -> usize {
    (sample_rate_hz as usize).saturating_mul(MAX_CAPTURE_SECONDS)
}

fn finish_interrupted_capture(
    mut capture: ActiveCapture,
    consumer: &mut Consumer<f32>,
    sample_rate_hz: u32,
    pause: impl FnOnce(),
) -> RecordedAudio {
    pause();
    // A final callback can enqueue audio after the normal drain. Snapshot the
    // tail even if the device could not pause, so new callbacks cannot extend it.
    let remaining = max_capture_samples(sample_rate_hz).saturating_sub(capture.samples.len());
    for _ in 0..consumer.slots().min(remaining) {
        let Ok(sample) = consumer.pop() else {
            break;
        };
        capture.samples.push(sample);
    }
    capture.finish(sample_rate_hz)
}

fn drain_audio(
    consumer: &mut Consumer<f32>,
    active: &mut Option<ActiveCapture>,
    events: &Sender<SpeechWorkerEvent>,
    sample_rate_hz: u32,
    microphone: &str,
) -> CaptureDrainOutcome {
    let Some(capture) = active.as_mut() else {
        drain_discard(consumer);
        return CaptureDrainOutcome::Active;
    };
    let max_samples = max_capture_samples(sample_rate_hz);
    while let Ok(sample) = consumer.pop() {
        capture.peak_since_report = capture.peak_since_report.max(sample.abs());
        capture.spectrum.push(sample);
        capture.samples.push(sample);
        if capture.samples.len() >= max_samples {
            let capture = active.take().expect("active capture was checked above");
            return CaptureDrainOutcome::LimitReached {
                recording: capture.finish(sample_rate_hz),
            };
        }
    }
    if capture.last_level_report.elapsed() >= LEVEL_INTERVAL {
        capture.last_level_report = Instant::now();
        let peak = mem::take(&mut capture.peak_since_report).clamp(0.0, 1.0);
        let spectrum = capture.spectrum.normalized_bands(sample_rate_hz, peak);
        let _ = events.send(SpeechWorkerEvent::AudioLevel {
            session_id: capture.session_id,
            peak,
            spectrum,
        });
        let captured_ms = capture.captured_ms(sample_rate_hz);
        let signal = capture.silence.observe(peak, captured_ms);
        report_microphone_signal(events, capture.session_id, signal, microphone);
    }
    CaptureDrainOutcome::Active
}

fn report_microphone_signal(
    events: &Sender<SpeechWorkerEvent>,
    session_id: SessionId,
    signal: Option<bool>,
    microphone: &str,
) {
    if let Some(silent) = signal {
        let _ = events.send(SpeechWorkerEvent::MicrophoneSignal {
            session_id,
            silent,
            microphone: microphone.to_owned(),
        });
    }
}

fn report_dropped_samples(counters: &CaptureCounters, session_id: SessionId) {
    let dropped = counters.dropped_samples.swap(0, Ordering::AcqRel);
    if dropped > 0 {
        eprintln!("audio ring overflowed; dropped {dropped} samples for session {session_id}");
    }
}

fn drain_discard(consumer: &mut Consumer<f32>) {
    for _ in 0..consumer.slots() {
        let _ = consumer.pop();
    }
}

fn finish_capture(
    active: &mut Option<ActiveCapture>,
    session_id: SessionId,
    sample_rate_hz: u32,
) -> Result<RecordedAudio, String> {
    let capture = active
        .take()
        .ok_or_else(|| "no recording is active".to_owned())?;
    if capture.session_id != session_id {
        *active = Some(capture);
        return Err("recording session identity does not match".to_owned());
    }
    Ok(capture.finish(sample_rate_hz))
}

fn snapshot_audio(
    capture: &ActiveCapture,
    sample_rate_hz: u32,
    source_start_sample: usize,
    max_segment_duration_ms: u64,
    cap_to_window: bool,
    already_previewed_through: Option<usize>,
) -> Option<RecordedAudio> {
    if source_start_sample > capture.samples.len() {
        return None;
    }
    let max_samples = (u64::from(sample_rate_hz).saturating_mul(max_segment_duration_ms) / 1000)
        .try_into()
        .unwrap_or(usize::MAX);
    let window_end = source_start_sample.saturating_add(max_samples);
    if capture.samples.len() > window_end && !cap_to_window {
        return None;
    }
    let source_total_samples = capture.samples.len().min(window_end);
    if already_previewed_through.is_some_and(|end| source_total_samples <= end) {
        return None;
    }
    let duration_ms = capture.samples.len() as u64 * 1000 / u64::from(sample_rate_hz.max(1));
    Some(RecordedAudio {
        session_id: capture.session_id,
        samples: capture.samples[source_start_sample..source_total_samples].to_vec(),
        sample_rate_hz,
        source_start_sample,
        source_total_samples,
        duration_ms,
    })
}

pub fn resample_bandlimited(input: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    if input.is_empty() || source_rate == 0 || target_rate == 0 {
        return Vec::new();
    }
    if source_rate == target_rate {
        return input.to_vec();
    }

    // Keep the 48-to-16 kHz filter cost on ordinary microphones. Higher
    // decimation factors need proportionally more source samples for the
    // same transition band at the output rate.
    const BASE_HALF_TAPS: u64 = 16;
    let half_taps = (BASE_HALF_TAPS * u64::from(source_rate))
        .div_ceil(3 * u64::from(target_rate))
        .clamp(BASE_HALF_TAPS, 128) as isize;
    let divisor = greatest_common_divisor(source_rate, target_rate);
    let input_step = u64::from(source_rate / divisor);
    let phase_count = usize::try_from(target_rate / divisor).unwrap_or(1).max(1);
    let cutoff = (f64::from(target_rate) / f64::from(source_rate)).min(1.0) * 0.94;
    let kernels = (0..phase_count)
        .map(|phase| {
            let fraction = phase as f64 / phase_count as f64;
            let mut kernel = (-half_taps..=half_taps)
                .map(|tap| {
                    let distance = tap as f64 - fraction;
                    let normalized = distance / (half_taps as f64 + 1.0);
                    let window = 0.42
                        + 0.5 * (std::f64::consts::PI * normalized).cos()
                        + 0.08 * (2.0 * std::f64::consts::PI * normalized).cos();
                    (cutoff * sinc(cutoff * distance) * window) as f32
                })
                .collect::<Vec<_>>();
            let sum = kernel.iter().sum::<f32>();
            if sum.abs() > f32::EPSILON {
                for coefficient in &mut kernel {
                    *coefficient /= sum;
                }
            }
            kernel
        })
        .collect::<Vec<_>>();

    let output_len =
        ((input.len() as u64 * u64::from(target_rate)) / u64::from(source_rate)) as usize;
    let mut output = Vec::with_capacity(output_len);
    let phase_denominator = phase_count as u64;
    for output_index in 0..output_len {
        let position_numerator = output_index as u64 * input_step;
        let center = (position_numerator / phase_denominator) as isize;
        let phase = (position_numerator % phase_denominator) as usize;
        let mut value = 0.0_f32;
        let mut used_weight = 0.0_f32;
        for (offset, coefficient) in (-half_taps..=half_taps).zip(&kernels[phase]) {
            let source_index = center + offset;
            if let Some(sample) = usize::try_from(source_index)
                .ok()
                .and_then(|index| input.get(index))
            {
                value += sample * coefficient;
                used_weight += coefficient;
            }
        }
        output.push(if used_weight.abs() > 1.0e-6 {
            value / used_weight
        } else {
            0.0
        });
    }
    output
}

fn greatest_common_divisor(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left.max(1)
}

fn sinc(value: f64) -> f64 {
    if value.abs() < 1.0e-12 {
        1.0
    } else {
        let radians = std::f64::consts::PI * value;
        radians.sin() / radians
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use rtrb::RingBuffer;
    use rust_protocol::SessionId;

    use super::{
        ActiveCapture, AudioRecorder, CaptureDrainOutcome, RecordedAudio, SPECTRUM_WINDOW_SAMPLES,
        SilenceWatch, SpectrumAnalyzer, capture_pipeline_needs_replacement, drain_audio,
        post_release_target_sample, resample_bandlimited, snapshot_audio, spectrum_band_frequency,
    };
    use rust_protocol::AUDIO_SPECTRUM_BANDS;

    #[test]
    fn resampler_preserves_duration() {
        let source = vec![0.0_f32; 48_000];
        assert_eq!(resample_bandlimited(&source, 48_000, 16_000).len(), 16_000);
    }

    #[test]
    fn constructing_a_recorder_does_not_open_a_microphone() {
        let (events, _) = mpsc::channel();
        let (inputs, _) = mpsc::channel();
        let recorder = AudioRecorder::new(events, inputs);
        assert!(recorder.pipeline.is_none());
        assert!(
            recorder
                .snapshot_source()
                .snapshot_from(SessionId::new(), 0, 1000, false, None)
                .is_none()
        );
    }

    #[test]
    fn the_endpoint_is_opened_directly_only_after_the_default_route_failed() {
        let opened = super::open_with_fallback(
            || Ok("default"),
            || panic!("a working default route needs no fallback"),
        );
        assert_eq!(opened.unwrap(), "default");

        let recovered =
            super::open_with_fallback(|| Err(anyhow::anyhow!("route lost")), || Ok("endpoint"));
        assert_eq!(recovered.unwrap(), "endpoint");

        let missing = super::open_with_fallback::<()>(
            || Err(anyhow::anyhow!("route lost")),
            || Err(anyhow::anyhow!("endpoint lost")),
        );
        assert_eq!(missing.unwrap_err().to_string(), "endpoint lost");
    }

    /// Opens the real default microphone without starting it, so no audio is
    /// captured. Run with `--ignored` on a machine that has a microphone.
    #[test]
    #[ignore = "needs a microphone"]
    fn a_faulted_stream_is_released_before_the_microphone_is_reopened() {
        use cpal::traits::{DeviceTrait, HostTrait};
        use std::sync::{Arc, atomic::Ordering};

        let (events, _received_events) = mpsc::channel();
        let (inputs, _received_inputs) = mpsc::channel();
        let mut recorder = AudioRecorder::new(events.clone(), inputs.clone());
        recorder.refresh_default_device().unwrap();
        let first = recorder.pipeline.as_ref().unwrap();
        let old_stream = Arc::downgrade(&first.stream);
        let device_id = first.device_id.clone();

        recorder.refresh_default_device().unwrap();
        assert!(old_stream.upgrade().is_some(), "a healthy stream is reused");

        let first = recorder.pipeline.as_ref().unwrap();
        first.counters.faulted.store(true, Ordering::Release);
        recorder.release_pipeline().unwrap();
        assert!(old_stream.upgrade().is_none(), "the lost client is gone");
        assert!(recorder.snapshot_commands.read().unwrap().is_none());

        recorder.refresh_default_device().unwrap();
        assert_eq!(recorder.pipeline.as_ref().unwrap().device_id, device_id);
        assert!(recorder.snapshot_commands.read().unwrap().is_some());

        let host = cpal::default_host();
        let endpoint_id = host.default_input_device().unwrap().id().unwrap();
        let endpoint = host.device_by_id(&endpoint_id).unwrap();
        super::CapturePipeline::open_device(endpoint, device_id, events, inputs).unwrap();
    }

    #[test]
    fn a_changed_default_microphone_does_not_cut_the_recording() {
        assert!(!super::ends_the_stream(cpal::ErrorKind::DeviceChanged));
        assert!(!super::ends_the_stream(cpal::ErrorKind::Xrun));
        assert!(super::ends_the_stream(cpal::ErrorKind::DeviceNotAvailable));
        assert!(super::ends_the_stream(cpal::ErrorKind::StreamInvalidated));
    }

    #[test]
    fn capture_is_rebound_only_for_a_new_or_failed_default_device() {
        assert!(!capture_pipeline_needs_replacement(
            "microphone-a",
            Some("microphone-a"),
            false
        ));
        assert!(capture_pipeline_needs_replacement(
            "microphone-a",
            Some("microphone-b"),
            false
        ));
        assert!(capture_pipeline_needs_replacement(
            "microphone-a",
            None,
            false
        ));
        assert!(capture_pipeline_needs_replacement(
            "microphone-a",
            Some("microphone-a"),
            true
        ));
    }

    #[test]
    fn missing_callbacks_expire_but_advancing_silent_frames_reset_the_timer() {
        let start = std::time::Instant::now();
        let limit = super::CAPTURE_CALLBACK_STALL;
        let mut progress = super::CallbackProgress {
            samples: 0,
            last_advance: start,
        };
        let almost_expired = start + limit - std::time::Duration::from_millis(1);
        assert!(!progress.is_stalled(0, almost_expired));
        assert!(progress.is_stalled(0, start + limit));

        // The worker counts every delivered frame, including digital silence.
        assert!(!progress.is_stalled(480, start + limit));
        assert!(progress.is_stalled(480, start + limit * 2));
    }

    #[test]
    fn reaching_the_recording_limit_preserves_the_first_five_minutes() {
        let session_id = SessionId::new();
        let (mut producer, mut consumer) = RingBuffer::new(302);
        for _ in 0..300 {
            producer.push(0.1).expect("fixture ring has capacity");
        }
        let mut active = Some(ActiveCapture {
            session_id,
            samples: Vec::new(),
            spectrum: SpectrumAnalyzer::new(),
            last_level_report: std::time::Instant::now(),
            peak_since_report: 0.0,
            callback_progress: None,
            silence: SilenceWatch::default(),
        });
        let (events, _received_events) = mpsc::channel();

        let outcome = drain_audio(&mut consumer, &mut active, &events, 1, "");

        assert!(matches!(
            outcome,
            CaptureDrainOutcome::LimitReached { recording }
                if recording.session_id == session_id
                    && recording.samples == vec![0.1; 300]
                    && recording.duration_ms == 300_000
        ));
        assert!(
            active.is_none(),
            "the next Begin must not see an active capture"
        );
    }

    #[test]
    fn an_interrupted_capture_keeps_only_the_tail_that_fits_its_session_limit() {
        for (captured, kept_tail) in [
            (2, &[0.2, 0.3][..]),
            (super::MAX_CAPTURE_SECONDS - 1, &[0.2][..]),
        ] {
            let session_id = SessionId::new();
            let (mut producer, mut consumer) = RingBuffer::new(4);
            let capture = ActiveCapture {
                session_id,
                samples: vec![0.1; captured],
                spectrum: SpectrumAnalyzer::new(),
                last_level_report: std::time::Instant::now(),
                peak_since_report: 0.0,
                callback_progress: None,
                silence: SilenceWatch::default(),
            };
            let recording = super::finish_interrupted_capture(capture, &mut consumer, 1, || {
                // Both samples arrive after the ordinary drain, before pause returns.
                producer.push(0.2).unwrap();
                producer.push(0.3).unwrap();
            });

            assert_eq!(recording.session_id, session_id);
            assert_eq!(recording.source_total_samples, captured + kept_tail.len());
            assert_eq!(
                recording.samples,
                [vec![0.1; captured], kept_tail.to_vec()].concat()
            );
            assert_eq!(
                recording.duration_ms,
                (captured + kept_tail.len()) as u64 * 1000
            );
            super::drain_discard(&mut consumer);
            assert_eq!(consumer.slots(), 0);
        }
    }

    #[test]
    fn high_rate_capture_rejects_energy_above_the_output_band() {
        let signal: Vec<_> = (0..192_000)
            .map(|index| (std::f32::consts::TAU * 12_000.0 * index as f32 / 192_000.0).sin())
            .collect();
        let resampled = resample_bandlimited(&signal, 192_000, 16_000);
        let interior = &resampled[256..resampled.len() - 256];
        let energy =
            interior.iter().map(|sample| sample * sample).sum::<f32>() / interior.len() as f32;
        assert!(
            energy.sqrt() < 0.02,
            "out-of-band energy aliased into speech: {energy}"
        );
    }

    #[test]
    fn downsampling_rejects_energy_above_the_target_nyquist_frequency() {
        let sine = |frequency: f32| {
            (0..48_000)
                .map(|index| {
                    (2.0 * std::f32::consts::PI * frequency * index as f32 / 48_000.0).sin()
                })
                .collect::<Vec<_>>()
        };
        let low = resample_bandlimited(&sine(1_000.0), 48_000, 16_000);
        let aliased = resample_bandlimited(&sine(12_000.0), 48_000, 16_000);
        let rms = |samples: &[f32]| {
            (samples[64..samples.len() - 64]
                .iter()
                .map(|sample| sample * sample)
                .sum::<f32>()
                / (samples.len() - 128) as f32)
                .sqrt()
        };
        assert!(rms(&low) > 0.65);
        assert!(rms(&aliased) < 0.02);
    }

    #[test]
    fn absolute_segments_preserve_total_timeline_and_copy_only_the_tail() {
        let recording = RecordedAudio {
            session_id: SessionId::new(),
            samples: (0..16_000).map(|sample| sample as f32).collect(),
            sample_rate_hz: 16_000,
            source_start_sample: 32_000,
            source_total_samples: 48_000,
            duration_ms: 3_000,
        };

        let tail = recording.segment_from_absolute(40_000).unwrap();
        assert_eq!(tail.source_start_sample, 40_000);
        assert_eq!(tail.source_total_samples, 48_000);
        assert_eq!(tail.duration_ms, 3_000);
        assert_eq!(tail.segment_duration_ms(), 500);
        assert_eq!(tail.samples.first(), Some(&8_000.0));
        assert!(recording.segment_from_absolute(31_999).is_none());
        assert!(recording.segment_from_absolute(48_001).is_none());
    }

    #[test]
    fn a_silent_microphone_is_reported_once_and_taken_back_when_it_recovers() {
        let mut watch = SilenceWatch::default();
        assert_eq!(watch.observe(0.0, 2_900), None);
        assert_eq!(watch.observe(0.0001, 3_000), Some(true));
        assert_eq!(watch.observe(0.0, 9_000), None);
        assert_eq!(watch.finish(0.0, 9_100), None);

        assert_eq!(watch.observe(0.2, 9_200), Some(false));
        assert_eq!(watch.observe(0.0, 20_000), None);
        assert_eq!(watch.finish(0.0, 20_000), None);
    }

    #[test]
    fn a_microphone_that_was_heard_may_be_silent_for_the_rest_of_the_recording() {
        let mut watch = SilenceWatch::default();
        assert_eq!(watch.observe(0.01, 40), None);
        assert_eq!(watch.observe(0.0, 60_000), None);
        assert_eq!(watch.finish(0.0, 60_000), None);
    }

    #[test]
    fn a_short_recording_without_any_sound_is_reported_at_its_end() {
        assert_eq!(SilenceWatch::default().finish(0.0, 1_200), Some(true));
        assert_eq!(SilenceWatch::default().finish(0.0, 400), None);
        // The last samples may be the first audible ones.
        assert_eq!(SilenceWatch::default().finish(0.1, 1_200), None);
    }

    #[test]
    fn an_oversized_speculative_tail_is_rejected_before_snapshot_allocation() {
        let capture = ActiveCapture {
            session_id: SessionId::new(),
            samples: vec![0.0; 20_000],
            spectrum: SpectrumAnalyzer::new(),
            last_level_report: std::time::Instant::now(),
            peak_since_report: 0.0,
            callback_progress: None,
            silence: SilenceWatch::default(),
        };

        assert!(snapshot_audio(&capture, 1_000, 5_000, 12_000, false, None).is_none());
        let bounded =
            snapshot_audio(&capture, 1_000, 8_000, 12_000, false, None).expect("bounded tail");
        assert_eq!(bounded.samples.len(), 12_000);

        let first =
            snapshot_audio(&capture, 1_000, 5_000, 12_000, true, None).expect("bounded prefix");
        assert_eq!(first.source_start_sample, 5_000);
        assert_eq!(first.source_total_samples, 17_000);
        assert_eq!(first.samples.len(), 12_000);
        assert_eq!(first.duration_ms, 20_000);
        assert!(snapshot_audio(&capture, 1_000, 5_000, 12_000, true, Some(17_000)).is_none());
    }

    #[test]
    fn release_fence_waits_for_real_audio_when_speech_reaches_key_up() {
        assert_eq!(post_release_target_sample(10_000, 9_999, 48_000), 12_880);
        assert_eq!(
            post_release_target_sample(u64::MAX - 5, u64::MAX - 6, 48_000),
            u64::MAX
        );
    }

    #[test]
    fn release_fence_is_free_after_a_natural_pause() {
        assert_eq!(post_release_target_sample(10_000, 5_000, 48_000), 10_000);
    }

    #[test]
    fn silent_spectrum_is_fixed_size_and_zeroed() {
        let mut analyzer = SpectrumAnalyzer::new();
        for _ in 0..SPECTRUM_WINDOW_SAMPLES {
            analyzer.push(0.0);
        }

        let bands = analyzer.normalized_bands(48_000, 0.0);
        assert_eq!(bands.len(), AUDIO_SPECTRUM_BANDS);
        assert!(bands.iter().all(|band| *band == 0.0));
    }

    #[test]
    fn spectrum_places_a_tone_in_the_nearest_logarithmic_band() {
        let sample_rate_hz = 48_000;
        let tone_hz = 440.0_f32;
        let mut analyzer = SpectrumAnalyzer::new();
        for index in 0..SPECTRUM_WINDOW_SAMPLES {
            analyzer.push(
                0.35 * (std::f32::consts::TAU * tone_hz * index as f32 / sample_rate_hz as f32)
                    .sin(),
            );
        }

        let bands = analyzer.normalized_bands(sample_rate_hz, 0.35);
        let strongest = bands
            .iter()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.total_cmp(right))
            .map(|(index, _)| index)
            .unwrap();
        let expected = (0..AUDIO_SPECTRUM_BANDS)
            .min_by(|left, right| {
                (spectrum_band_frequency(*left, sample_rate_hz) - tone_hz)
                    .abs()
                    .total_cmp(&(spectrum_band_frequency(*right, sample_rate_hz) - tone_hz).abs())
            })
            .unwrap();

        assert!(strongest.abs_diff(expected) <= 1);
        assert!(bands[strongest] > 0.8);
        assert!(bands.iter().all(|band| (0.0..=1.0).contains(band)));
    }
}
