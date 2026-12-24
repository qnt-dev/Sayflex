use std::{
    fmt,
    num::NonZeroU32,
    slice,
    sync::{Mutex, TryLockError},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION,
                    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
                    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
                DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput6,
                IDXGIOutputDuplication, IDXGIResource,
            },
        },
        UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
    },
    core::{Error as WindowsError, Interface},
};

use rust_protocol::PhysicalRect;

use super::{
    CAPTURE_REUSE_TTL, CaptureError, CapturedOutput, DesktopCapture, DesktopCaptureBackend,
    Rotation, ensure_within_byte_cap, hdr, next_capture_generation,
};

const FRAME_TIMEOUT_MILLIS: u32 = 250;
const CACHED_FRAME_WAIT_MILLIS: u32 = 16;
const BOOTSTRAP_FRAME_DEADLINE: Duration = Duration::from_millis(100);

#[cfg(test)]
thread_local! {
    static PROBE_TEXTURE_FORMAT: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootstrapFrameDisposition {
    Use,
    Retry,
    TimedOut,
}

fn classify_bootstrap_frame(
    last_present_time: i64,
    elapsed: Duration,
) -> BootstrapFrameDisposition {
    if last_present_time != 0 {
        BootstrapFrameDisposition::Use
    } else if elapsed < BOOTSTRAP_FRAME_DEADLINE {
        BootstrapFrameDisposition::Retry
    } else {
        BootstrapFrameDisposition::TimedOut
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureTopologyEntry {
    bounds: PhysicalRect,
    dpi_scale_milli: u32,
}

fn topology_requires_rebuild(
    cached: &[CaptureTopologyEntry],
    current: &[CaptureTopologyEntry],
) -> bool {
    cached != current
}

fn replace_session<T, E>(
    slot: &mut Option<T>,
    create: impl FnOnce() -> Result<T, E>,
) -> Result<(), E> {
    // Release every old duplication before DuplicateOutput is called again.
    drop(slot.take());
    *slot = Some(create()?);
    Ok(())
}

/// A timeout leaves the duplication usable. After any other error it may stay
/// broken, so the next request must start with a new session.
fn capture_or_drop_session<S, T>(
    slot: &mut Option<S>,
    capture: impl FnOnce(&mut S) -> Result<T, CaptureError>,
) -> Result<T, CaptureError> {
    let result = capture(slot.as_mut().expect("DXGI session was just created"));
    if !matches!(result, Ok(_) | Err(CaptureError::TemporaryUnavailable(_))) {
        *slot = None;
    }
    result
}

pub struct DxgiDesktopCaptureBackend {
    session: Mutex<Option<DxgiCaptureSession>>,
}

impl fmt::Debug for DxgiDesktopCaptureBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DxgiDesktopCaptureBackend")
            .finish_non_exhaustive()
    }
}

impl Default for DxgiDesktopCaptureBackend {
    fn default() -> Self {
        Self {
            session: Mutex::new(None),
        }
    }
}

impl DxgiDesktopCaptureBackend {
    pub(super) fn expire_cached_frames(&self, now: Instant) {
        // The UI thread calls this. The session stays locked while a capture runs.
        let mut session = match self.session.try_lock() {
            Ok(session) => session,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if let Some(session) = session.as_mut() {
            for output in &mut session.outputs {
                if let Some(frame) = output.last_frame.as_mut() {
                    frame.expire(now, CAPTURE_REUSE_TTL);
                }
                if output
                    .last_frame
                    .as_ref()
                    .is_some_and(|frame| frame.frame.is_none())
                {
                    output.last_frame = None;
                }
            }
        }
    }
}

impl DesktopCaptureBackend for DxgiDesktopCaptureBackend {
    fn capture(&self) -> Result<DesktopCapture, CaptureError> {
        let topology = current_topology()?;
        // A capture that hangs in the display driver keeps the session. Waiting
        // for it would only delay the other method.
        let mut session = match self.session.try_lock() {
            Ok(session) => session,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(CaptureError::BackendFailure(
                    "another capture is still running".to_owned(),
                ));
            }
        };
        if session.as_ref().is_none_or(|session| {
            topology_requires_rebuild(&session.topology, &topology)
                || !unsafe { session.factory.IsCurrent() }.as_bool()
        }) {
            replace_session(&mut session, DxgiCaptureSession::create)?;
        }
        let result = capture_or_drop_session(&mut session, DxgiCaptureSession::capture);
        if !matches!(result, Err(CaptureError::AccessLost)) {
            return result;
        }

        // Desktop Duplication objects are invalid after a mode switch, UAC
        // transition, driver reset, or output reconfiguration. Rebuild once in
        // place so the next request does not inherit the lost session.
        replace_session(&mut session, DxgiCaptureSession::create)?;
        capture_or_drop_session(&mut session, DxgiCaptureSession::capture)
    }
}

fn current_topology() -> Result<Vec<CaptureTopologyEntry>, CaptureError> {
    let mut topology = crate::region_selection::attached_monitor_regions()
        .map_err(CaptureError::BackendFailure)?
        .into_iter()
        .map(|region| CaptureTopologyEntry {
            bounds: region.bounds,
            dpi_scale_milli: region.dpi_scale_milli,
        })
        .collect::<Vec<_>>();
    topology.sort_by_key(|entry| {
        (
            entry.bounds.x,
            entry.bounds.y,
            entry.bounds.width,
            entry.bounds.height,
            entry.dpi_scale_milli,
        )
    });
    Ok(topology)
}

struct DxgiCaptureSession {
    factory: IDXGIFactory1,
    topology: Vec<CaptureTopologyEntry>,
    outputs: Vec<DxgiOutputCapture>,
}

impl DxgiCaptureSession {
    fn create() -> Result<Self, CaptureError> {
        // SAFETY: DXGI returns reference-counted COM interfaces. Each is owned by
        // its Rust wrapper and released automatically after the copied CPU frame is
        // detached into Vec<u8> storage.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|error| map_dxgi_error_at("CreateDXGIFactory1", error))?;
        let mut outputs = Vec::new();
        let mut adapter_index = 0;
        loop {
            let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(map_dxgi_error_at("EnumAdapters1", error)),
            };
            append_adapter_outputs(&adapter, &mut outputs)?;
            adapter_index += 1;
        }
        if outputs.is_empty() {
            return Err(CaptureError::NoOutputs);
        }
        outputs.sort_by_key(|output| {
            (
                output.bounds.x,
                output.bounds.y,
                output.bounds.width,
                output.bounds.height,
            )
        });
        let topology = outputs
            .iter()
            .map(|output| CaptureTopologyEntry {
                bounds: output.bounds,
                dpi_scale_milli: output.dpi_scale_milli,
            })
            .collect();
        Ok(Self {
            factory,
            topology,
            outputs,
        })
    }

    fn capture(&mut self) -> Result<DesktopCapture, CaptureError> {
        let mut captures = Vec::with_capacity(self.outputs.len());
        for output in &mut self.outputs {
            if let Some(hdr_color) = output.hdr_color.as_mut()
                && let Some(white) = hdr::sdr_white_level(&hdr_color.device_name)
                && white != hdr_color.sdr_white
            {
                hdr_color.sdr_white = white;
                output.last_frame = None;
            }
            let now = Instant::now();
            let last_frame = output
                .last_frame
                .as_mut()
                .and_then(|frame| frame.take_or_expire(now, CAPTURE_REUSE_TTL));
            let captured = capture_output(
                &output.device,
                &output.context,
                &output.duplication,
                output.bounds,
                output.dpi_scale_milli,
                output.hdr_color.as_ref().map(|color| color.sdr_white),
                last_frame.as_ref(),
            )?;
            output.last_frame = Some(CachedFrame::new(captured.clone(), Instant::now()));
            captures.push(captured);
        }
        DesktopCapture::try_new(next_capture_generation(), captures)
    }
}

struct DxgiOutputCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    bounds: PhysicalRect,
    dpi_scale_milli: u32,
    last_frame: Option<CachedFrame>,
    hdr_color: Option<HdrColor>,
}

struct HdrColor {
    device_name: [u16; 32],
    sdr_white: NonZeroU32,
}

struct CachedFrame {
    frame: Option<CapturedOutput>,
    captured_at: Instant,
}

impl CachedFrame {
    fn new(frame: CapturedOutput, captured_at: Instant) -> Self {
        Self {
            frame: Some(frame),
            captured_at,
        }
    }

    fn take_or_expire(&mut self, now: Instant, ttl: Duration) -> Option<CapturedOutput> {
        let frame = self.frame.take();
        if now.saturating_duration_since(self.captured_at) <= ttl {
            frame
        } else {
            None
        }
    }

    fn expire(&mut self, now: Instant, ttl: Duration) {
        if now.saturating_duration_since(self.captured_at) > ttl {
            self.frame = None;
        }
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.frame
            .as_ref()
            .map_or(0, CapturedOutput::owned_frame_bytes)
    }
}

fn append_adapter_outputs(
    adapter: &IDXGIAdapter1,
    captures: &mut Vec<DxgiOutputCapture>,
) -> Result<(), CaptureError> {
    let mut adapter_device = None;
    let mut output_index = 0;
    loop {
        let output = match unsafe { adapter.EnumOutputs(output_index) } {
            Ok(output) => output,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(map_dxgi_error_at("EnumOutputs", error)),
        };
        output_index += 1;
        let description = unsafe { output.GetDesc() }
            .map_err(|error| map_dxgi_error_at("IDXGIOutput::GetDesc", error))?;
        if !description.AttachedToDesktop.as_bool() {
            continue;
        }
        // An adapter without a monitor may refuse a device. It must not stop
        // the capture of the other adapters.
        if adapter_device.is_none() {
            adapter_device = Some(create_device(adapter)?);
        }
        let (device, context) = adapter_device
            .as_ref()
            .expect("the adapter device was just created");
        let output: IDXGIOutput1 = output
            .cast()
            .map_err(|error| map_dxgi_error_at("IDXGIOutput1 cast", error))?;
        let desktop_width = u32::try_from(
            description.DesktopCoordinates.right - description.DesktopCoordinates.left,
        )
        .map_err(|_| CaptureError::InvalidGeometry)?;
        let desktop_height = u32::try_from(
            description.DesktopCoordinates.bottom - description.DesktopCoordinates.top,
        )
        .map_err(|_| CaptureError::InvalidGeometry)?;
        let fp16_bytes = u64::from(desktop_width)
            .saturating_mul(u64::from(desktop_height))
            .saturating_mul(8);
        let (duplication, hdr_color) = duplicate_output(
            &output,
            device,
            description.DeviceName,
            fp16_bytes <= super::MAX_CAPTURE_BYTES as u64,
        )?;
        captures.push(DxgiOutputCapture {
            device: device.clone(),
            context: context.clone(),
            duplication,
            bounds: PhysicalRect {
                x: description.DesktopCoordinates.left,
                y: description.DesktopCoordinates.top,
                width: desktop_width,
                height: desktop_height,
            },
            dpi_scale_milli: dpi_scale_milli(description.Monitor),
            last_frame: None,
            hdr_color,
        });
    }
    Ok(())
}

fn duplicate_output(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
    device_name: [u16; 32],
    allows_fp16_size: bool,
) -> Result<(IDXGIOutputDuplication, Option<HdrColor>), CaptureError> {
    if allows_fp16_size
        && let Ok(output6) = output.cast::<IDXGIOutput6>()
        && let Ok(description) = unsafe { output6.GetDesc1() }
        && description.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        && let Some(sdr_white) = hdr::sdr_white_level(&device_name)
    {
        let formats = [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
        // IDXGIOutput6 inherits IDXGIOutput5. Include the documented BGRA8
        // fallback alongside FP16 scRGB, and keep the original error semantics.
        match unsafe { output6.DuplicateOutput1(device, 0, &formats) } {
            Ok(duplication) => {
                return Ok((
                    duplication,
                    Some(HdrColor {
                        device_name,
                        sdr_white,
                    }),
                ));
            }
            Err(error) if error.code() == DXGI_ERROR_UNSUPPORTED => {}
            Err(error) => return Err(map_dxgi_error_at("DuplicateOutput1", error)),
        }
    }
    unsafe { output.DuplicateOutput(device) }
        .map(|duplication| (duplication, None))
        .map_err(|error| map_dxgi_error_at("DuplicateOutput", error))
}

fn create_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(map_dxgi_error)?;
    match (device, context) {
        (Some(device), Some(context)) => Ok((device, context)),
        _ => Err(CaptureError::BackendFailure(
            "D3D11CreateDevice returned no device context".into(),
        )),
    }
}

fn capture_output(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    duplication: &IDXGIOutputDuplication,
    bounds: PhysicalRect,
    dpi_scale_milli: u32,
    sdr_white: Option<NonZeroU32>,
    last_frame: Option<&CapturedOutput>,
) -> Result<CapturedOutput, CaptureError> {
    let bootstrap_started = Instant::now();
    let (frame_info, desktop_resource, mut lease) = loop {
        let elapsed = bootstrap_started.elapsed();
        let remaining = BOOTSTRAP_FRAME_DEADLINE.saturating_sub(elapsed);
        let timeout_millis = u32::try_from(remaining.as_millis())
            .unwrap_or(FRAME_TIMEOUT_MILLIS)
            .clamp(1, FRAME_TIMEOUT_MILLIS);
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource: Option<IDXGIResource> = None;
        let acquire_result = unsafe {
            duplication.AcquireNextFrame(
                if last_frame.is_some() {
                    CACHED_FRAME_WAIT_MILLIS
                } else {
                    timeout_millis
                },
                &mut frame_info,
                &mut desktop_resource,
            )
        };
        if let Err(error) = acquire_result {
            if error.code() == DXGI_ERROR_WAIT_TIMEOUT
                && let Some(last_frame) = last_frame
            {
                return Ok(last_frame.clone());
            }
            return Err(map_dxgi_error(error));
        }
        let mut lease = AcquiredFrame::new(duplication);
        if frame_info.LastPresentTime == 0
            && let Some(last_frame) = last_frame
        {
            lease.release()?;
            return Ok(last_frame.clone());
        }
        match classify_bootstrap_frame(frame_info.LastPresentTime, bootstrap_started.elapsed()) {
            BootstrapFrameDisposition::Use => {
                break (frame_info, desktop_resource, lease);
            }
            BootstrapFrameDisposition::Retry => {
                lease.release()?;
            }
            BootstrapFrameDisposition::TimedOut => {
                lease.release()?;
                return Err(CaptureError::TemporaryUnavailable(
                    "DXGI did not produce a presented desktop frame within 100 ms".into(),
                ));
            }
        }
    };
    let protected_content_masked = frame_info.ProtectedContentMaskedOut.as_bool();
    let desktop_resource = desktop_resource.ok_or_else(|| {
        CaptureError::BackendFailure("DXGI returned a frame without a resource".into())
    })?;
    let texture: ID3D11Texture2D = desktop_resource.cast().map_err(map_dxgi_error)?;
    let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut texture_desc) };
    #[cfg(test)]
    PROBE_TEXTURE_FORMAT.set(Some(texture_desc.Format.0));
    let scrgb = match texture_desc.Format {
        DXGI_FORMAT_B8G8R8A8_UNORM => None,
        DXGI_FORMAT_R16G16B16A16_FLOAT if sdr_white.is_some() => {
            sdr_white.map(hdr::ScrgbToSrgb::new)
        }
        other => {
            return Err(CaptureError::BackendFailure(format!(
                "DXGI returned unsupported desktop format {other:?}"
            )));
        }
    };
    let duplication_desc = unsafe { duplication.GetDesc() };
    let rotation = map_rotation(duplication_desc.Rotation)?;
    let expected_source_dimensions = rotation.source_dimensions(bounds.width, bounds.height);
    if (texture_desc.Width, texture_desc.Height) != expected_source_dimensions {
        return Err(CaptureError::BackendFailure(format!(
            "DXGI frame dimensions {}x{} do not match output {}x{} with {rotation:?}",
            texture_desc.Width, texture_desc.Height, bounds.width, bounds.height
        )));
    }

    let tight_stride = texture_desc
        .Width
        .checked_mul(4)
        .ok_or(CaptureError::StrideOverflow {
            width: texture_desc.Width,
        })?;
    let input_pixel_bytes = if scrgb.is_some() { 8 } else { 4 };
    let input_stride =
        texture_desc
            .Width
            .checked_mul(input_pixel_bytes)
            .ok_or(CaptureError::StrideOverflow {
                width: texture_desc.Width,
            })?;
    ensure_within_byte_cap(u64::from(input_stride) * u64::from(texture_desc.Height))?;
    let byte_len = super::checked_byte_len(tight_stride, texture_desc.Height)?;

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: texture_desc.Width,
        Height: texture_desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: texture_desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(map_dxgi_error)?;
    let staging = staging.ok_or_else(|| {
        CaptureError::BackendFailure("D3D11 staging texture was not created".into())
    })?;
    unsafe { context.CopyResource(&staging, &texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(map_dxgi_error)?;
    let mapped_guard = MappedTexture::new(context, &staging);
    if mapped.pData.is_null() {
        return Err(CaptureError::BackendFailure(
            "D3D11 mapped the staging texture to null".into(),
        ));
    }
    if mapped.RowPitch < input_stride {
        return Err(CaptureError::StrideTooSmall {
            minimum: input_stride,
            actual: mapped.RowPitch,
        });
    }
    let last_source_row = texture_desc
        .Height
        .checked_sub(1)
        .ok_or(CaptureError::InvalidGeometry)?;
    let source_len = isize::try_from(
        u64::from(mapped.RowPitch) * u64::from(last_source_row) + u64::from(input_stride),
    )
    .map_err(|_| CaptureError::InvalidGeometry)? as usize;
    // The map stays live for all scanlines. The last row need not include padding.
    let mapped_pixels = unsafe { slice::from_raw_parts(mapped.pData.cast::<u8>(), source_len) };
    let mut rgba = vec![0_u8; byte_len];
    for (row, target_row) in rgba.chunks_exact_mut(tight_stride as usize).enumerate() {
        let source_start = row * mapped.RowPitch as usize;
        let source_row = &mapped_pixels[source_start..source_start + input_stride as usize];
        if let Some(transform) = &scrgb {
            transform.convert_row(source_row, target_row);
        } else {
            for (source, target) in source_row
                .chunks_exact(4)
                .zip(target_row.chunks_exact_mut(4))
            {
                target.copy_from_slice(&[source[2], source[1], source[0], u8::MAX]);
            }
        }
    }
    drop(mapped_guard);
    lease.release()?;

    CapturedOutput::try_new_with_protection(
        bounds,
        rotation,
        dpi_scale_milli,
        tight_stride,
        rgba,
        protected_content_masked,
    )
}

fn map_rotation(rotation: DXGI_MODE_ROTATION) -> Result<Rotation, CaptureError> {
    if rotation == DXGI_MODE_ROTATION_IDENTITY {
        Ok(Rotation::Identity)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        Ok(Rotation::Rotate90)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        Ok(Rotation::Rotate180)
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        Ok(Rotation::Rotate270)
    } else {
        Err(CaptureError::UnsupportedRotation)
    }
}

fn dpi_scale_milli(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> u32 {
    let mut dpi_x = 96;
    let mut dpi_y = 96;
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_err() {
        return 1_000;
    }
    dpi_x.saturating_mul(1_000) / 96
}

fn map_dxgi_error(error: WindowsError) -> CaptureError {
    let code = error.code();
    if code == DXGI_ERROR_ACCESS_LOST {
        CaptureError::AccessLost
    } else if code == E_ACCESSDENIED {
        CaptureError::SecureDesktop
    } else if code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || code == DXGI_ERROR_WAIT_TIMEOUT
        || code == DXGI_ERROR_UNSUPPORTED
    {
        CaptureError::TemporaryUnavailable(format!("0x{:08X}", code.0 as u32))
    } else {
        CaptureError::BackendFailure(format!("{error} (0x{:08X})", code.0 as u32))
    }
}

fn map_dxgi_error_at(stage: &str, error: WindowsError) -> CaptureError {
    match map_dxgi_error(error) {
        CaptureError::BackendFailure(detail) => {
            CaptureError::BackendFailure(format!("{stage}: {detail}"))
        }
        CaptureError::TemporaryUnavailable(detail) => {
            CaptureError::TemporaryUnavailable(format!("{stage}: {detail}"))
        }
        typed => typed,
    }
}

struct AcquiredFrame<'a> {
    duplication: &'a IDXGIOutputDuplication,
    active: bool,
}

impl<'a> AcquiredFrame<'a> {
    fn new(duplication: &'a IDXGIOutputDuplication) -> Self {
        Self {
            duplication,
            active: true,
        }
    }

    fn release(&mut self) -> Result<(), CaptureError> {
        if self.active {
            unsafe { self.duplication.ReleaseFrame() }.map_err(map_dxgi_error)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = unsafe { self.duplication.ReleaseFrame() };
        }
    }
}

struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl<'a> MappedTexture<'a> {
    fn new(context: &'a ID3D11DeviceContext, texture: &'a ID3D11Texture2D) -> Self {
        Self { context, texture }
    }
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        rc::Rc,
        time::{Duration, Instant},
    };

    use rust_protocol::PhysicalRect;

    use super::{
        BootstrapFrameDisposition, CachedFrame, CaptureTopologyEntry, DxgiDesktopCaptureBackend,
        capture_or_drop_session, classify_bootstrap_frame, replace_session,
        topology_requires_rebuild,
    };
    use crate::screen_capture::{
        CAPTURE_REUSE_TTL, CaptureError, CapturedOutput, DesktopCaptureBackend, Rotation,
        WindowsDesktopCaptureBackend,
    };

    #[test]
    fn a_capture_that_never_returns_blocks_neither_the_ui_nor_the_next_capture() {
        let backend = WindowsDesktopCaptureBackend::default();
        let stuck = backend.dxgi();
        let _running = stuck.session.lock().unwrap();
        // It does not wait for the driver, and the other method takes over.
        assert!(stuck.capture().is_err());
        backend.expire_reuse_frames();

        backend.abandon_stuck_capture();
        assert!(backend.dxgi().session.try_lock().is_ok());
    }

    #[test]
    fn only_a_timeout_keeps_a_failed_session() {
        let mut slot = Some(());
        assert_eq!(capture_or_drop_session(&mut slot, |()| Ok(7)), Ok(7));
        assert!(slot.is_some());
        let timeout = CaptureError::TemporaryUnavailable("no new frame".into());
        assert!(capture_or_drop_session(&mut slot, |()| Err::<(), _>(timeout)).is_err());
        assert!(slot.is_some());
        for error in [
            CaptureError::AccessLost,
            CaptureError::BackendFailure("device removed".into()),
            CaptureError::OverlappingOutputs {
                first: 0,
                second: 1,
            },
        ] {
            slot = Some(());
            assert_eq!(
                capture_or_drop_session(&mut slot, |()| Err::<(), _>(error.clone())),
                Err(error)
            );
            assert!(slot.is_none());
        }
    }

    #[test]
    fn rebuilding_releases_old_duplication_before_create_and_clears_failed_slot() {
        struct Session(Rc<Cell<bool>>);
        impl Drop for Session {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let live = Rc::new(Cell::new(true));
        let mut slot = Some(Session(live.clone()));
        replace_session(&mut slot, || {
            assert!(!live.get(), "old duplication must be gone before create");
            live.set(true);
            Ok::<_, ()>(Session(live.clone()))
        })
        .unwrap();
        assert!(live.get());
        assert!(
            replace_session(&mut slot, || {
                assert!(!live.get());
                Err::<Session, _>("DuplicateOutput failed")
            })
            .is_err()
        );
        assert!(slot.is_none());
    }

    #[test]
    #[ignore = "opt-in real DXGI capture; does not store desktop pixels"]
    fn real_topology_rebuild_releases_duplication_before_recreating_it() {
        assert_eq!(std::env::var("SAYFLEX_DXGI_REAL_PROBE").as_deref(), Ok("1"));
        let backend = DxgiDesktopCaptureBackend::default();
        let first = backend.capture().expect("initial DXGI capture");
        assert!(first.output_bounds().len() > 0);
        drop(first);
        backend
            .session
            .lock()
            .unwrap()
            .as_mut()
            .expect("session exists")
            .topology
            .clear();
        let rebuilt = backend.capture().expect("DXGI topology rebuild");
        assert!(rebuilt.output_bounds().len() > 0);
        drop(rebuilt);
        let repeated = backend.capture().expect("DXGI capture after rebuild");
        assert!(repeated.output_bounds().len() > 0);
    }

    #[test]
    fn a_fresh_duplication_retries_the_zero_timestamp_frame_but_accepts_the_next_present() {
        assert_eq!(
            classify_bootstrap_frame(0, Duration::from_millis(5)),
            BootstrapFrameDisposition::Retry
        );
        assert_eq!(
            classify_bootstrap_frame(3_463_825_522_915, Duration::from_millis(10)),
            BootstrapFrameDisposition::Use
        );
    }

    #[test]
    fn a_driver_that_never_presents_is_bounded_instead_of_spinning_forever() {
        assert_eq!(
            classify_bootstrap_frame(0, Duration::from_millis(100)),
            BootstrapFrameDisposition::TimedOut
        );
    }

    #[test]
    fn cached_capture_resources_survive_unchanged_desktops_but_not_layout_or_dpi_changes() {
        let original = [CaptureTopologyEntry {
            bounds: PhysicalRect {
                x: 0,
                y: 0,
                width: 1_920,
                height: 1_080,
            },
            dpi_scale_milli: 1_000,
        }];
        assert!(!topology_requires_rebuild(&original, &original));

        let scaled = [CaptureTopologyEntry {
            dpi_scale_milli: 1_250,
            ..original[0]
        }];
        assert!(topology_requires_rebuild(&original, &scaled));

        let moved = [CaptureTopologyEntry {
            bounds: PhysicalRect {
                x: -1_920,
                ..original[0].bounds
            },
            ..original[0]
        }];
        assert!(topology_requires_rebuild(&original, &moved));
    }

    #[test]
    fn cached_cpu_frames_are_consumed_or_dropped_at_the_short_ttl() {
        let captured_at = Instant::now();
        let frame = CapturedOutput::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            Rotation::Identity,
            1_000,
            4,
            vec![1, 2, 3, 255],
        )
        .unwrap();
        let mut reusable = CachedFrame::new(frame.clone(), captured_at);
        assert_eq!(
            reusable.take_or_expire(captured_at + CAPTURE_REUSE_TTL, CAPTURE_REUSE_TTL,),
            Some(frame.clone())
        );
        assert_eq!(reusable.retained_bytes(), 0);

        let mut expired = CachedFrame::new(frame, captured_at);
        assert_eq!(
            expired.take_or_expire(
                captured_at + CAPTURE_REUSE_TTL + Duration::from_millis(1),
                CAPTURE_REUSE_TTL,
            ),
            None
        );
        assert_eq!(expired.retained_bytes(), 0);
    }
}

#[cfg(test)]
mod hdr_capture_tests {
    use std::{env, ptr::null_mut};

    use windows::core::w;
    use windows_sys::Win32::{
        Foundation::{HINSTANCE, HWND, POINT, RECT},
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{
                ClientToScreen, CreateSolidBrush, DeleteObject, FillRect, GdiFlush, GetDC,
                ReleaseDC, UpdateWindow,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW,
                SW_SHOWNOACTIVATE, ShowWindow, UnregisterClassW, WNDCLASSW, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
            },
        },
    };

    use super::*;

    const SWATCH_CLASS: windows_sys::core::PCWSTR = w!("SayFlexHDRCaptureProbe").0;
    const PATCH_WIDTH: i32 = 40;
    const SWATCH_HEIGHT: i32 = 60;
    const SWATCHES: [([u8; 3], [u8; 4]); 5] = [
        ([8, 8, 8], [8, 8, 8, 255]),
        ([32, 96, 160], [32, 96, 160, 255]),
        ([100, 220, 40], [100, 220, 40, 255]),
        ([128, 128, 128], [128, 128, 128, 255]),
        // The highlight shoulder maps nominal SDR white to about sRGB 249.
        ([255, 255, 255], [249, 249, 249, 255]),
    ];

    struct DpiGuard(DPI_AWARENESS_CONTEXT);

    impl Drop for DpiGuard {
        fn drop(&mut self) {
            // SAFETY: restore the thread's context returned at setup.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }

    struct SwatchWindow {
        hwnd: HWND,
        instance: HINSTANCE,
    }

    impl SwatchWindow {
        fn new(left: i32, top: i32) -> Self {
            // SAFETY: a null module name selects this executable, owned for the test lifetime.
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            assert!(!instance.is_null(), "get the probe module");
            // WindowFromPoint skips STATIC text controls. Use the default hit test
            // of a top-level window registered by this test.
            let class = WNDCLASSW {
                lpfnWndProc: Some(DefWindowProcW),
                hInstance: instance,
                lpszClassName: SWATCH_CLASS,
                ..Default::default()
            };
            // SAFETY: Win32 copies the class registration with a system window procedure.
            assert_ne!(
                unsafe { RegisterClassW(&class) },
                0,
                "register the probe window class"
            );
            let mut window = Self {
                hwnd: null_mut(),
                instance,
            };
            // SAFETY: the class is registered and the test supplies no user pointer.
            window.hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    SWATCH_CLASS,
                    w!("SayFlex HDR capture test").0,
                    WS_POPUP,
                    left,
                    top,
                    PATCH_WIDTH * SWATCHES.len() as i32,
                    SWATCH_HEIGHT,
                    null_mut(),
                    null_mut(),
                    instance,
                    std::ptr::null(),
                )
            };
            assert!(!window.hwnd.is_null(), "create the probe window");
            // SAFETY: this test owns the window and shows it without activation.
            unsafe {
                ShowWindow(window.hwnd, SW_SHOWNOACTIVATE);
                UpdateWindow(window.hwnd);
            }
            window
        }

        fn paint(&self) {
            // SAFETY: this DC and its brushes are owned and released within this block.
            unsafe {
                let dc = GetDC(self.hwnd);
                assert!(!dc.is_null(), "get the probe window DC");
                let painted = SWATCHES.iter().enumerate().all(|(index, ([r, g, b], _))| {
                    let color = u32::from(*r) | (u32::from(*g) << 8) | (u32::from(*b) << 16);
                    let brush = CreateSolidBrush(color);
                    if brush.is_null() {
                        return false;
                    }
                    let left = index as i32 * PATCH_WIDTH;
                    let rect = RECT {
                        left,
                        top: 0,
                        right: left + PATCH_WIDTH,
                        bottom: SWATCH_HEIGHT,
                    };
                    let result = FillRect(dc, &rect, brush) != 0;
                    DeleteObject(brush);
                    result
                });
                let flushed = GdiFlush() != 0;
                ReleaseDC(self.hwnd, dc);
                assert!(painted && flushed, "paint the probe color swatch");
                assert!(DwmFlush() >= 0, "flush the compositor");
            }
        }

        fn crop_rect(&self) -> PhysicalRect {
            let mut client = RECT::default();
            let mut origin = POINT::default();
            // SAFETY: both output pointers are writable and the window is alive.
            unsafe {
                assert_ne!(GetClientRect(self.hwnd, &mut client), 0);
                assert_ne!(ClientToScreen(self.hwnd, &mut origin), 0);
            }
            assert_eq!(client.right, PATCH_WIDTH * SWATCHES.len() as i32);
            assert_eq!(client.bottom, SWATCH_HEIGHT);
            PhysicalRect {
                x: origin.x,
                y: origin.y,
                width: client.right as u32,
                height: client.bottom as u32,
            }
        }

        fn assert_samples_unobstructed(&self, crop: PhysicalRect) {
            for index in 0..SWATCHES.len() {
                let point = POINT {
                    x: crop.x + index as i32 * PATCH_WIDTH + PATCH_WIDTH / 2,
                    y: crop.y + SWATCH_HEIGHT / 2,
                };
                // SAFETY: this only queries the owner at a point in the probe window.
                assert_eq!(
                    unsafe { WindowFromPoint(point) },
                    self.hwnd,
                    "probe window is occluded"
                );
            }
        }
    }

    impl Drop for SwatchWindow {
        fn drop(&mut self) {
            // SAFETY: both resources were created by this test thread. Unregister
            // after destroying the window, including on an assertion failure.
            unsafe {
                if !self.hwnd.is_null() {
                    DestroyWindow(self.hwnd);
                }
                UnregisterClassW(SWATCH_CLASS, self.instance);
            }
        }
    }

    fn find_output(name: &str) -> (IDXGIAdapter1, IDXGIOutput6) {
        // SAFETY: DXGI returns reference-counted interfaces.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().expect("create DXGI factory");
            for index in 0.. {
                let adapter = match factory.EnumAdapters1(index) {
                    Ok(adapter) => adapter,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => panic!("enumerate adapters: {error}"),
                };
                for index in 0.. {
                    let output = match adapter.EnumOutputs(index) {
                        Ok(output) => output,
                        Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(error) => panic!("enumerate outputs: {error}"),
                    };
                    let desc = output.GetDesc().expect("get output identity");
                    let end = desc
                        .DeviceName
                        .iter()
                        .position(|&char| char == 0)
                        .unwrap_or(desc.DeviceName.len());
                    if desc.AttachedToDesktop.as_bool()
                        && String::from_utf16_lossy(&desc.DeviceName[..end])
                            .eq_ignore_ascii_case(name)
                    {
                        return (
                            adapter,
                            output
                                .cast()
                                .expect("get IDXGIOutput6 for the named output"),
                        );
                    }
                }
            }
        }
        panic!("no attached DXGI output named {name}");
    }

    #[test]
    #[ignore = "opt-in real HDR capture; requires a named HDR-enabled output and an interactive desktop"]
    fn real_hdr_capture_converts_a_private_sdr_swatch() {
        assert_eq!(env::var("SAYFLEX_DXGI_REAL_PROBE").as_deref(), Ok("1"));
        let name = env::var("SAYFLEX_DXGI_HDR_MONITOR").expect("name the target DXGI output");
        // SAFETY: changes only this test thread's coordinate context and is restored by the guard.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        assert!(!previous.is_null(), "enter physical DPI coordinates");
        let _dpi_guard = DpiGuard(previous);
        let (adapter, output) = find_output(&name);
        // SAFETY: the selected output is attached and its interface is alive.
        let desc = unsafe { output.GetDesc1() }.expect("get HDR color space");
        assert_eq!(
            desc.ColorSpace, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
            "enable HDR on {name} before the test"
        );
        let desktop = desc.DesktopCoordinates;
        let bounds = PhysicalRect {
            x: desktop.left,
            y: desktop.top,
            width: u32::try_from(desktop.right - desktop.left).unwrap(),
            height: u32::try_from(desktop.bottom - desktop.top).unwrap(),
        };
        assert!(bounds.width >= 300 && bounds.height >= 160);
        ensure_within_byte_cap(u64::from(bounds.width) * u64::from(bounds.height) * 8).unwrap();
        let swatch = SwatchWindow::new(bounds.x + 48, bounds.y + 48);
        swatch.paint();
        let crop = swatch.crop_rect();
        assert_eq!((crop.x, crop.y), (bounds.x + 48, bounds.y + 48));
        swatch.assert_samples_unobstructed(crop);

        let (device, context) =
            create_device(&adapter).expect("create D3D11 device on the selected adapter");
        let output: IDXGIOutput1 = output.cast().unwrap();
        let (duplication, color) = duplicate_output(&output, &device, desc.DeviceName, true)
            .expect("duplicate the selected output");
        let white = color
            .expect("capture selected the HDR duplication path")
            .sdr_white;
        swatch.paint();
        PROBE_TEXTURE_FORMAT.set(None);
        let captured = capture_output(
            &device,
            &context,
            &duplication,
            bounds,
            dpi_scale_milli(desc.Monitor),
            Some(white),
            None,
        )
        .expect("capture the selected HDR output");
        assert_eq!(
            PROBE_TEXTURE_FORMAT.get(),
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT.0),
            "the acquired frame must be FP16"
        );
        swatch.assert_samples_unobstructed(crop);
        let frame = DesktopCapture::try_new(next_capture_generation(), vec![captured])
            .expect("wrap the selected capture")
            .crop(crop)
            .expect("copy only our test swatch");
        assert_eq!(frame.rect, crop);
        assert_eq!(frame.stride, crop.width * 4);
        for (index, (_, expected)) in SWATCHES.iter().enumerate() {
            let x = index * PATCH_WIDTH as usize + PATCH_WIDTH as usize / 2;
            let y = SWATCH_HEIGHT as usize / 2;
            let offset = y * frame.stride as usize + x * 4;
            let actual: [u8; 4] = frame.pixels[offset..offset + 4].try_into().unwrap();
            assert_eq!(actual[3], 255, "swatch {index} alpha");
            assert!(
                actual[..3]
                    .iter()
                    .zip(expected.iter())
                    .all(|(&a, &b)| a.abs_diff(b) <= 3),
                "swatch {index}: {actual:?}, expected {expected:?}"
            );
            println!("hdr_swatch index={index} rgba={actual:?} expected={expected:?}");
        }
        println!(
            "hdr_capture output={name} texture=R16G16B16A16_FLOAT sdr_white={} crop={crop:?}",
            white.get()
        );
    }
}
