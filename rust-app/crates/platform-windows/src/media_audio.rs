//! Reads the sound of an audio or video file with the codecs of Windows.
//!
//! Media Foundation is loaded by hand. Windows editions without the media
//! features do not have it, and an ordinary import would keep the whole speech
//! worker from starting there.

mod ogg;

use std::{
    ffi::c_void, io::Read, marker::PhantomData, os::windows::ffi::OsStrExt, path::Path, slice,
};

use thiserror::Error;
use windows::{
    Win32::{
        Media::MediaFoundation::{
            IMFAttributes, IMFByteStream, IMFMediaType, IMFSample, IMFSourceReader,
            MF_BYTESTREAM_CONTENT_TYPE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION, MF_SOURCE_READER_ALL_STREAMS,
            MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
            MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
            MF_SOURCE_READERF_ERROR, MF_VERSION, MFAudioFormat_Float, MFMediaType_Audio,
            MFSTARTUP_LITE,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
        UI::Shell::SHCreateMemStream,
    },
    core::{HRESULT, Interface, PCWSTR},
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

#[derive(Debug, Error)]
pub enum MediaAudioError {
    #[error("this edition of Windows has no media features")]
    NoMediaFeatures,
    /// The format is unknown, the file is damaged, or it cannot be opened.
    #[error("Windows cannot read this file: {0}")]
    Unreadable(windows::core::Error),
    #[error("the file has no sound")]
    NoSound,
}

type StartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type ShutdownFn = unsafe extern "system" fn() -> HRESULT;
type CreateMediaTypeFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateReaderFn = unsafe extern "system" fn(PCWSTR, *mut c_void, *mut *mut c_void) -> HRESULT;
type WrapStreamFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
type CreateStreamReaderFn =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;

/// An Ogg file is held in memory, for a moment three times. This is a whole
/// day of speech.
const MAX_OGG_BYTES: u64 = 200 * 1024 * 1024;

/// Media Foundation counts time in units of 100 nanoseconds.
const TIME_UNITS_PER_MS: u64 = 10_000;
/// Codecs begin a few hundredths of a second late.
const SMALLEST_GAP: u64 = 500 * TIME_UNITS_PER_MS;
/// A long gap is handed out in pieces.
const LONGEST_SILENCE: u64 = 10_000 * TIME_UNITS_PER_MS;
/// Where the first sound may begin when the length of the file is unknown.
const LATEST_BEGINNING_MS: u64 = 10 * 60 * 1_000;
/// Beyond this a time stamp is damaged.
const LONGEST_FILE: u64 = 48 * 3_600_000 * TIME_UNITS_PER_MS;

#[derive(Clone, Copy)]
struct MediaFoundation {
    startup: StartupFn,
    shutdown: ShutdownFn,
    create_media_type: CreateMediaTypeFn,
    create_reader: CreateReaderFn,
    wrap_stream: WrapStreamFn,
    create_stream_reader: CreateStreamReaderFn,
}

impl MediaFoundation {
    fn load() -> Option<Self> {
        let library = |name: PCWSTR| {
            // The two libraries stay loaded for the life of the process.
            let module = unsafe {
                LoadLibraryExW(name.0, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
            };
            (!module.is_null()).then_some(module)
        };
        let platform = library(windows::core::w!("mfplat.dll"))?;
        let reader = library(windows::core::w!("mfreadwrite.dll"))?;
        // Every signature above is the documented one of its function.
        unsafe {
            Some(Self {
                startup: std::mem::transmute::<unsafe extern "system" fn() -> isize, StartupFn>(
                    GetProcAddress(platform, c"MFStartup".as_ptr().cast())?,
                ),
                shutdown: std::mem::transmute::<unsafe extern "system" fn() -> isize, ShutdownFn>(
                    GetProcAddress(platform, c"MFShutdown".as_ptr().cast())?,
                ),
                create_media_type: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreateMediaTypeFn,
                >(GetProcAddress(
                    platform,
                    c"MFCreateMediaType".as_ptr().cast(),
                )?),
                create_reader: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreateReaderFn,
                >(GetProcAddress(
                    reader,
                    c"MFCreateSourceReaderFromURL".as_ptr().cast(),
                )?),
                wrap_stream: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    WrapStreamFn,
                >(GetProcAddress(
                    platform,
                    c"MFCreateMFByteStreamOnStream".as_ptr().cast(),
                )?),
                create_stream_reader: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreateStreamReaderFn,
                >(GetProcAddress(
                    reader,
                    c"MFCreateSourceReaderFromByteStream".as_ptr().cast(),
                )?),
            })
        }
    }
}

/// Media Foundation and COM for this thread, released in reverse order.
struct Session {
    media: MediaFoundation,
    com: bool,
    _this_thread: PhantomData<*const ()>,
}

impl Session {
    fn start() -> Result<Self, MediaAudioError> {
        let media = MediaFoundation::load().ok_or(MediaAudioError::NoMediaFeatures)?;
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        if let Err(error) = unsafe { (media.startup)(MF_VERSION, MFSTARTUP_LITE) }.ok() {
            if com {
                unsafe { CoUninitialize() };
            }
            return Err(MediaAudioError::Unreadable(error));
        }
        Ok(Self {
            media,
            com,
            _this_thread: PhantomData,
        })
    }
}

impl Session {
    fn open_file(&self, path: &Path) -> windows::core::Result<IMFSourceReader> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        unsafe {
            (self.media.create_reader)(PCWSTR(wide.as_ptr()), std::ptr::null_mut(), &mut raw)
                .ok()?;
            Ok(IMFSourceReader::from_raw(raw))
        }
    }

    fn open_webm(&self, webm: &[u8]) -> windows::core::Result<IMFSourceReader> {
        unsafe {
            let memory = SHCreateMemStream(Some(webm)).ok_or_else(|| {
                windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY)
            })?;
            let mut raw = std::ptr::null_mut();
            (self.media.wrap_stream)(memory.as_raw(), &mut raw).ok()?;
            let stream = IMFByteStream::from_raw(raw);
            // Without a file name, only this says what the bytes are.
            stream
                .cast::<IMFAttributes>()?
                .SetString(&MF_BYTESTREAM_CONTENT_TYPE, windows::core::w!("video/webm"))?;
            let mut raw = std::ptr::null_mut();
            (self.media.create_stream_reader)(stream.as_raw(), std::ptr::null_mut(), &mut raw)
                .ok()?;
            Ok(IMFSourceReader::from_raw(raw))
        }
    }
}

fn ogg_as_webm(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut data = vec![0; 4];
    file.read_exact(&mut data).ok()?;
    if data != b"OggS" || file.metadata().ok()?.len() > MAX_OGG_BYTES {
        return None;
    }
    file.read_to_end(&mut data).ok()?;
    ogg::to_webm(&data)
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.media.shutdown)();
            if self.com {
                CoUninitialize();
            }
        }
    }
}

/// The sound of one file as a stream of mono samples.
pub struct MediaAudio {
    // Fields are dropped in this order: the reader before Media Foundation.
    reader: IMFSourceReader,
    session: Session,
    channels: usize,
    sample_rate_hz: u32,
    duration_ms: Option<u64>,
    finished: bool,
    broke_off: bool,
    /// How much sound was read, and where the piece in `waiting` belongs.
    position: u64,
    waiting: Option<(u64, IMFSample)>,
    /// The time that counts as the beginning, once the first sound was read.
    begins_at: Option<u64>,
}

const AUDIO_STREAM: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

impl MediaAudio {
    pub fn open(path: &Path) -> Result<Self, MediaAudioError> {
        let session = Session::start()?;
        let reader = match ogg_as_webm(path) {
            Some(webm) => session.open_webm(&webm),
            None => session.open_file(path),
        }
        .map_err(MediaAudioError::Unreadable)?;
        unsafe {
            // Decoding the pictures of a video would only cost time.
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            reader
                .SetStreamSelection(AUDIO_STREAM, true)
                .map_err(|_| MediaAudioError::NoSound)?;
            let mut raw = std::ptr::null_mut();
            (session.media.create_media_type)(&mut raw)
                .ok()
                .map_err(MediaAudioError::Unreadable)?;
            let wanted = IMFMediaType::from_raw(raw);
            wanted
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|()| wanted.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float))
                .and_then(|()| reader.SetCurrentMediaType(AUDIO_STREAM, None, &wanted))
                .map_err(MediaAudioError::Unreadable)?;
        }
        let duration_ms = unsafe {
            reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        }
        .ok()
        .and_then(|value| u64::try_from(&value).ok())
        .map(|duration| duration / TIME_UNITS_PER_MS)
        .filter(|duration| *duration > 0);
        let mut audio = Self {
            reader,
            session,
            channels: 1,
            sample_rate_hz: 0,
            duration_ms,
            finished: false,
            broke_off: false,
            position: 0,
            waiting: None,
            begins_at: None,
        };
        audio.read_format()?;
        Ok(audio)
    }

    fn read_format(&mut self) -> Result<(), MediaAudioError> {
        let (channels, rate) = unsafe {
            let format = self
                .reader
                .GetCurrentMediaType(AUDIO_STREAM)
                .map_err(MediaAudioError::Unreadable)?;
            (
                format.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS),
                format.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND),
            )
        };
        match (channels, rate) {
            (Ok(channels @ 1..=64), Ok(rate @ 1..)) => {
                self.channels = channels as usize;
                self.sample_rate_hz = rate;
                Ok(())
            }
            _ => Err(MediaAudioError::NoSound),
        }
    }

    /// May change between two calls of [`Self::read`], for example in a radio
    /// recording joined from several parts.
    #[must_use]
    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// What the file says about itself. A damaged or streamed file may say
    /// nothing.
    #[must_use]
    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }

    /// Whether an error ended the sound before the end of the file.
    #[must_use]
    pub fn broke_off(&self) -> bool {
        self.broke_off
    }

    /// Appends the next piece of sound. `false` at the end of the file.
    ///
    /// A sound track may begin late or have gaps. Silence takes their place,
    /// so that the number of samples always tells the time.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, MediaAudioError> {
        while self.waiting.is_some() || !self.finished {
            if let Some((starts_at, sample)) = self.waiting.take() {
                let gap = starts_at.saturating_sub(self.position);
                if gap >= SMALLEST_GAP && starts_at <= LONGEST_FILE {
                    let silence = gap.min(LONGEST_SILENCE);
                    let count =
                        silence * u64::from(self.sample_rate_hz) / (1_000 * TIME_UNITS_PER_MS);
                    samples.resize(samples.len() + count as usize, 0.0);
                    self.position += silence;
                    self.waiting = Some((starts_at, sample));
                    return Ok(true);
                }
                let added = unsafe { self.append(&sample, samples) }
                    .map_err(MediaAudioError::Unreadable)?;
                self.position += added as u64 * 1_000 * TIME_UNITS_PER_MS
                    / u64::from(self.sample_rate_hz.max(1));
                if added > 0 {
                    return Ok(true);
                }
                continue;
            }
            let mut flags = 0;
            let mut time = 0;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                self.reader.ReadSample(
                    AUDIO_STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )
            }
            .map_err(MediaAudioError::Unreadable)?;
            let has = |flag: i32| flags & flag as u32 != 0;
            self.broke_off |= has(MF_SOURCE_READERF_ERROR.0);
            self.finished = has(MF_SOURCE_READERF_ENDOFSTREAM.0) || self.broke_off;
            if has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0) {
                self.read_format()?;
            }
            // Without a sample there is a gap in the stream, but more follows.
            self.waiting = sample.map(|sample| {
                let time = u64::try_from(time).unwrap_or(0);
                let begins_at = *self
                    .begins_at
                    .get_or_insert_with(|| beginning(time, self.duration_ms));
                (time.saturating_sub(begins_at), sample)
            });
        }
        Ok(false)
    }

    /// # Safety
    /// `sample` must hold 32-bit floating point sound, the format that `open`
    /// asked the reader for.
    unsafe fn append(
        &self,
        sample: &IMFSample,
        samples: &mut Vec<f32>,
    ) -> windows::core::Result<usize> {
        let before = samples.len();
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut bytes = 0;
            buffer.Lock(&mut data, None, Some(&mut bytes))?;
            if !data.is_null() {
                let interleaved = slice::from_raw_parts(data, bytes as usize);
                samples.extend(
                    interleaved
                        .chunks_exact(self.channels * size_of::<f32>())
                        .map(mono),
                );
            }
            buffer.Unlock()?;
        }
        Ok(samples.len() - before)
    }
}

/// Where the clock of a file begins, by the time of its first sound. A sound
/// track may begin late. A part cut out of a broadcast keeps the clock of the
/// broadcast instead, and that lies beyond the length of the file.
fn beginning(first: u64, duration_ms: Option<u64>) -> u64 {
    let latest = duration_ms.unwrap_or(LATEST_BEGINNING_MS);
    if first / TIME_UNITS_PER_MS >= latest {
        first
    } else {
        0
    }
}

/// One moment of all channels as one sample. Speech in surround sound often
/// comes from a single channel, and the plain average would hide it.
fn mono(frame: &[u8]) -> f32 {
    let channels = frame.len() / size_of::<f32>();
    let sum: f32 = frame
        .chunks_exact(size_of::<f32>())
        .map(|value| f32::from_ne_bytes([value[0], value[1], value[2], value[3]]))
        // A damaged file can hold anything.
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(-1.0, 1.0))
        .sum();
    let share = if channels > 2 {
        (channels as f32).sqrt()
    } else {
        channels as f32
    };
    (sum / share).clamp(-1.0, 1.0)
}

impl std::fmt::Debug for MediaAudio {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MediaAudio")
            .field("channels", &self.channels)
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("duration_ms", &self.duration_ms)
            .field("com", &self.session.com)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{MediaAudio, MediaAudioError, TIME_UNITS_PER_MS, beginning};

    #[test]
    fn a_late_sound_track_waits_but_the_clock_of_a_broadcast_does_not_count() {
        let first = |milliseconds: u64| milliseconds * TIME_UNITS_PER_MS;
        assert_eq!(beginning(first(5_000), Some(60_000)), 0);
        assert_eq!(beginning(first(5_000), None), 0);
        assert_eq!(beginning(first(3_600_000), Some(60_000)), first(3_600_000));
        assert_eq!(beginning(first(3_600_000), None), first(3_600_000));
    }

    /// One second of a stereo tone: the left channel only, so the mono result
    /// has half its height.
    fn wave_file() -> tempfile::TempPath {
        let rate = 44_100_u32;
        let mut data = Vec::new();
        for index in 0..rate {
            let value = (f64::from(index) * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin();
            data.extend(((value * 16_000.0) as i16).to_le_bytes());
            data.extend(0_i16.to_le_bytes());
        }
        let mut file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let mut header = Vec::new();
        header.extend(b"RIFF");
        header.extend((36 + data.len() as u32).to_le_bytes());
        header.extend(b"WAVEfmt ");
        header.extend(16_u32.to_le_bytes());
        header.extend(1_u16.to_le_bytes());
        header.extend(2_u16.to_le_bytes());
        header.extend(rate.to_le_bytes());
        header.extend((rate * 4).to_le_bytes());
        header.extend(4_u16.to_le_bytes());
        header.extend(16_u16.to_le_bytes());
        header.extend(b"data");
        header.extend((data.len() as u32).to_le_bytes());
        file.write_all(&header).unwrap();
        file.write_all(&data).unwrap();
        // Windows refuses to read a file that is still open for writing.
        file.into_temp_path()
    }

    #[test]
    fn damaged_and_surround_samples_stay_usable() {
        let frame = |values: &[f32]| {
            super::mono(
                &values
                    .iter()
                    .flat_map(|value| value.to_ne_bytes())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(frame(&[0.5, 0.25]), 0.375);
        assert_eq!(frame(&[f32::NAN]), 0.0);
        assert_eq!(frame(&[f32::INFINITY, 0.5]), 0.25);
        assert_eq!(frame(&[1e30]), 1.0);
        // The centre channel of a film.
        assert!(frame(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0]) > 0.2);
    }

    #[test]
    fn a_stereo_wave_file_becomes_mono_samples() {
        let file = wave_file();
        let mut audio = match MediaAudio::open(&file) {
            Ok(audio) => audio,
            // Windows N on a build machine.
            Err(MediaAudioError::NoMediaFeatures) => return,
            Err(error) => panic!("{error}"),
        };
        assert_eq!(audio.sample_rate_hz(), 44_100);
        assert_eq!(audio.duration_ms(), Some(1_000));
        let mut samples = Vec::new();
        while audio.read(&mut samples).unwrap() {}
        assert_eq!(samples.len(), 44_100);
        let peak = samples
            .iter()
            .fold(0.0_f32, |peak, value| peak.max(value.abs()));
        assert!((0.23..0.26).contains(&peak), "peak {peak}");
        assert!(!audio.read(&mut samples).unwrap());
    }

    /// `SAYFLEX_MEDIA_FILES=a.mp3;b.mp4 cargo test … -- --ignored`
    #[test]
    #[ignore = "reads the files named in SAYFLEX_MEDIA_FILES"]
    fn reads_real_files() {
        let files = std::env::var("SAYFLEX_MEDIA_FILES").unwrap();
        for file in files.split(';') {
            let path = std::path::Path::new(file);
            let result = MediaAudio::open(path).and_then(|mut audio| {
                let mut samples = Vec::new();
                while audio.read(&mut samples)? {}
                Ok((audio.sample_rate_hz(), audio.duration_ms(), samples.len()))
            });
            println!("{file}: {result:?}");
        }
    }

    #[test]
    fn a_file_without_sound_is_refused() {
        let mut file = tempfile::Builder::new().suffix(".mp3").tempfile().unwrap();
        file.write_all(b"this is not music").unwrap();
        let file = file.into_temp_path();
        assert!(MediaAudio::open(&file).is_err());
        assert!(MediaAudio::open(&file.with_extension("missing")).is_err());
    }
}
