use rust_protocol::PhysicalRect;
#[cfg(windows)]
use std::time::{Duration, Instant};
use thiserror::Error;

#[cfg(windows)]
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicU64, Ordering},
};

#[cfg(windows)]
mod display_layout;
#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
mod gdi;
#[cfg(windows)]
mod hdr;

const BYTES_PER_PIXEL: u32 = 4;
pub const MAX_CAPTURE_BYTES: usize = 512 * 1024 * 1024;
#[cfg(windows)]
pub const CAPTURE_REUSE_TTL: Duration = Duration::from_millis(250);

#[cfg(windows)]
static CAPTURE_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CaptureError {
    #[error("the capture region has no area")]
    EmptyRegion,
    #[error("the capture region is outside the virtual desktop")]
    OutsideDesktop,
    #[error("capture geometry exceeds the supported coordinate range")]
    InvalidGeometry,
    #[error("RGBA stride {actual} is smaller than the required {minimum} bytes")]
    StrideTooSmall { minimum: u32, actual: u32 },
    #[error("RGBA stride overflows for a {width}-pixel-wide frame")]
    StrideOverflow { width: u32 },
    #[error("RGBA buffer length is {actual} bytes, expected {expected}")]
    InvalidBufferLength { expected: usize, actual: usize },
    #[error("capture would allocate {requested} bytes, above the {limit}-byte safety limit")]
    AllocationTooLarge { requested: u64, limit: usize },
    #[error("captured outputs {first} and {second} overlap")]
    OverlappingOutputs { first: usize, second: usize },
    #[error("no attached desktop outputs were found")]
    NoOutputs,
    #[error("the desktop capture backend is temporarily unavailable: {0}")]
    TemporaryUnavailable(String),
    #[error("desktop duplication access was lost")]
    AccessLost,
    #[error("protected content was masked in the captured frame")]
    ProtectedContent,
    #[error("the secure desktop cannot be captured")]
    SecureDesktop,
    #[error("the output reports an unsupported rotation")]
    UnsupportedRotation,
    #[error("desktop capture failed: {0}")]
    BackendFailure(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

impl Rotation {
    #[must_use]
    pub const fn source_dimensions(self, desktop_width: u32, desktop_height: u32) -> (u32, u32) {
        match self {
            Self::Identity | Self::Rotate180 => (desktop_width, desktop_height),
            Self::Rotate90 | Self::Rotate270 => (desktop_height, desktop_width),
        }
    }

    fn source_point(
        self,
        desktop_x: u32,
        desktop_y: u32,
        source_width: u32,
        source_height: u32,
    ) -> (u32, u32) {
        match self {
            Self::Identity => (desktop_x, desktop_y),
            Self::Rotate90 => (desktop_y, source_height - 1 - desktop_x),
            Self::Rotate180 => (source_width - 1 - desktop_x, source_height - 1 - desktop_y),
            Self::Rotate270 => (source_width - 1 - desktop_y, desktop_x),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFrame {
    pub rect: PhysicalRect,
    pub stride: u32,
    pub pixels: Vec<u8>,
    display_reported_protected_content: bool,
}

impl RgbaFrame {
    pub fn try_new(rect: PhysicalRect, stride: u32, pixels: Vec<u8>) -> Result<Self, CaptureError> {
        validate_rect(rect)?;
        let minimum = rect
            .width
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(CaptureError::StrideOverflow { width: rect.width })?;
        if stride < minimum {
            return Err(CaptureError::StrideTooSmall {
                minimum,
                actual: stride,
            });
        }
        let expected = checked_byte_len(stride, rect.height)?;
        if pixels.len() != expected {
            return Err(CaptureError::InvalidBufferLength {
                expected,
                actual: pixels.len(),
            });
        }
        Ok(Self {
            rect,
            stride,
            pixels,
            display_reported_protected_content: false,
        })
    }

    /// An intersecting output reported masking somewhere in its desktop frame.
    #[must_use]
    pub const fn display_reported_protected_content(&self) -> bool {
        self.display_reported_protected_content
    }

    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.rect.width, self.rect.height)
    }

    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.rect.width || y >= self.rect.height {
            return None;
        }
        let offset = y as usize * self.stride as usize + x as usize * BYTES_PER_PIXEL as usize;
        self.pixels
            .get(offset..offset + BYTES_PER_PIXEL as usize)
            .map(|pixel| [pixel[0], pixel[1], pixel[2], pixel[3]])
    }

    fn has_visible_rgb(&self) -> bool {
        self.pixels
            .chunks_exact(BYTES_PER_PIXEL as usize)
            .any(|pixel| pixel[0] != 0 || pixel[1] != 0 || pixel[2] != 0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedOutput {
    pub bounds: PhysicalRect,
    pub rotation: Rotation,
    pub dpi_scale_milli: u32,
    frame: RgbaFrame,
    protected_content_masked: bool,
}

impl CapturedOutput {
    pub fn try_new(
        bounds: PhysicalRect,
        rotation: Rotation,
        dpi_scale_milli: u32,
        stride: u32,
        pixels: Vec<u8>,
    ) -> Result<Self, CaptureError> {
        Self::try_new_with_protection(bounds, rotation, dpi_scale_milli, stride, pixels, false)
    }

    pub(crate) fn try_new_with_protection(
        bounds: PhysicalRect,
        rotation: Rotation,
        dpi_scale_milli: u32,
        stride: u32,
        pixels: Vec<u8>,
        protected_content_masked: bool,
    ) -> Result<Self, CaptureError> {
        validate_rect(bounds)?;
        let (source_width, source_height) = rotation.source_dimensions(bounds.width, bounds.height);
        let frame = RgbaFrame::try_new(
            PhysicalRect {
                x: 0,
                y: 0,
                width: source_width,
                height: source_height,
            },
            stride,
            pixels,
        )?;
        Ok(Self {
            bounds,
            rotation,
            dpi_scale_milli,
            frame,
            protected_content_masked,
        })
    }

    fn rgba_at_desktop(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let (source_x, source_y) =
            self.rotation
                .source_point(x, y, self.frame.rect.width, self.frame.rect.height);
        self.frame.pixel(source_x, source_y)
    }

    fn owned_frame_bytes(&self) -> usize {
        self.frame.pixels.len()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopCapture {
    generation: u64,
    outputs: Vec<CapturedOutput>,
    bounds: PhysicalRect,
    backend: CaptureBackendKind,
    #[cfg(windows)]
    gdi_layout: Option<display_layout::DisplayLayout>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureBackendKind {
    #[default]
    Unknown,
    Primary,
    Fallback,
}

impl DesktopCapture {
    pub fn try_new(generation: u64, outputs: Vec<CapturedOutput>) -> Result<Self, CaptureError> {
        if outputs.is_empty() {
            return Err(CaptureError::NoOutputs);
        }
        for (first_index, first) in outputs.iter().enumerate() {
            for (second_index, second) in outputs.iter().enumerate().skip(first_index + 1) {
                if intersection(first.bounds, second.bounds)?.is_some() {
                    return Err(CaptureError::OverlappingOutputs {
                        first: first_index,
                        second: second_index,
                    });
                }
            }
        }
        let total_bytes = outputs.iter().try_fold(0_u64, |total, output| {
            total
                .checked_add(output.owned_frame_bytes() as u64)
                .ok_or(CaptureError::InvalidGeometry)
        })?;
        ensure_within_byte_cap(total_bytes)?;
        let bounds = bounding_rect(outputs.iter().map(|output| output.bounds))?;
        Ok(Self {
            generation,
            outputs,
            bounds,
            backend: CaptureBackendKind::Unknown,
            #[cfg(windows)]
            gdi_layout: None,
        })
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub const fn bounds(&self) -> PhysicalRect {
        self.bounds
    }

    #[must_use]
    pub const fn backend(&self) -> CaptureBackendKind {
        self.backend
    }

    /// Checks the topology saved with a GDI capture. When no snapshot was
    /// available, callers still use the ordinary capture rectangle checks.
    #[must_use]
    pub fn captured_gdi_layout_is_current(&self) -> bool {
        #[cfg(windows)]
        if let Some(captured_layout) = &self.gdi_layout {
            return display_layout::active_layout().as_ref() == Some(captured_layout);
        }
        true
    }

    fn with_backend(mut self, backend: CaptureBackendKind) -> Self {
        self.backend = backend;
        self
    }

    pub fn output_bounds(&self) -> impl ExactSizeIterator<Item = PhysicalRect> + '_ {
        self.outputs.iter().map(|output| output.bounds)
    }

    #[must_use]
    pub fn owned_frame_bytes(&self) -> usize {
        self.outputs
            .iter()
            .map(CapturedOutput::owned_frame_bytes)
            .sum()
    }

    fn has_visible_rgb(&self) -> bool {
        self.outputs
            .iter()
            .any(|output| output.frame.has_visible_rgb())
    }

    pub fn crop(&self, requested: PhysicalRect) -> Result<RgbaFrame, CaptureError> {
        let frame = self.crop_for_selection_preview(requested)?;
        if frame.display_reported_protected_content && !frame.has_visible_rgb() {
            return Err(CaptureError::ProtectedContent);
        }
        Ok(frame)
    }

    /// Copies the frozen frame for the selection overlay. A monitor already
    /// masked by DXGI can still appear black while another monitor is selectable.
    /// Use `crop` for the selection submitted to OCR or saved as a screenshot.
    pub fn crop_for_selection_preview(
        &self,
        requested: PhysicalRect,
    ) -> Result<RgbaFrame, CaptureError> {
        validate_rect(requested)?;
        let clipped = intersection(requested, self.bounds)?.ok_or(CaptureError::OutsideDesktop)?;
        let stride =
            clipped
                .width
                .checked_mul(BYTES_PER_PIXEL)
                .ok_or(CaptureError::StrideOverflow {
                    width: clipped.width,
                })?;
        let byte_len = checked_byte_len(stride, clipped.height)?;
        let mut pixels = vec![0; byte_len];
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = u8::MAX;
        }

        let mut display_reported_protected_content = false;
        for output in &self.outputs {
            let Some(copy_rect) = intersection(clipped, output.bounds)? else {
                continue;
            };
            display_reported_protected_content |= output.protected_content_masked;
            for desktop_y in copy_rect.y..rect_bottom(copy_rect)? {
                for desktop_x in copy_rect.x..rect_right(copy_rect)? {
                    let output_x = (i64::from(desktop_x) - i64::from(output.bounds.x)) as u32;
                    let output_y = (i64::from(desktop_y) - i64::from(output.bounds.y)) as u32;
                    let target_x = (i64::from(desktop_x) - i64::from(clipped.x)) as usize;
                    let target_y = (i64::from(desktop_y) - i64::from(clipped.y)) as usize;
                    let offset = target_y * stride as usize + target_x * BYTES_PER_PIXEL as usize;
                    if let Some(rgba) = output.rgba_at_desktop(output_x, output_y) {
                        pixels[offset..offset + BYTES_PER_PIXEL as usize].copy_from_slice(&rgba);
                    }
                }
            }
        }
        let mut frame = RgbaFrame::try_new(clipped, stride, pixels)?;
        frame.display_reported_protected_content = display_reported_protected_content;
        Ok(frame)
    }
}

pub trait DesktopCaptureBackend: Send + Sync {
    fn capture(&self) -> Result<DesktopCapture, CaptureError>;
}

pub fn capture_with_fallback(
    primary: &dyn DesktopCaptureBackend,
    fallback: &dyn DesktopCaptureBackend,
) -> Result<DesktopCapture, CaptureError> {
    match primary.capture() {
        // Some display drivers return an empty DXGI frame without reporting a
        // failure. Keep any reported protection for the per-monitor crop.
        Ok(capture)
            if !capture
                .outputs
                .iter()
                .any(|output| output.protected_content_masked)
                && !capture.has_visible_rgb() =>
        {
            fallback
                .capture()
                .map(|capture| capture.with_backend(CaptureBackendKind::Fallback))
        }
        Ok(capture) => Ok(capture.with_backend(CaptureBackendKind::Primary)),
        // Windows refuses these on purpose; another method must not go around it.
        Err(error @ (CaptureError::SecureDesktop | CaptureError::ProtectedContent)) => Err(error),
        // A removed device, a driver reset or mirrored outputs stop only
        // Desktop Duplication.
        Err(_) => fallback
            .capture()
            .map(|capture| capture.with_backend(CaptureBackendKind::Fallback)),
    }
}

#[cfg(windows)]
pub use dxgi::DxgiDesktopCaptureBackend;
#[cfg(windows)]
pub use gdi::GdiDesktopCaptureBackend;

#[cfg(windows)]
const AVOID_HUNG_DXGI_FOR: Duration = Duration::from_secs(10 * 60);

#[cfg(windows)]
#[derive(Debug, Default)]
pub struct WindowsDesktopCaptureBackend {
    dxgi: Mutex<Arc<DxgiDesktopCaptureBackend>>,
    /// Desktop Duplication hung. Until then the other method is asked at once.
    dxgi_avoided_until: Mutex<Option<Instant>>,
    gdi: GdiDesktopCaptureBackend,
}

#[cfg(windows)]
impl WindowsDesktopCaptureBackend {
    /// Never waits for a running capture: that one replaces the frames itself.
    pub fn expire_reuse_frames(&self) {
        self.dxgi().expire_cached_frames(Instant::now());
    }

    /// Call this when a capture did not return in time. A display driver may
    /// hold it, and its session, forever. The next captures do without that
    /// driver, and a later one gets a new session.
    pub fn abandon_stuck_capture(&self) {
        *self
            .dxgi_avoided_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now() + AVOID_HUNG_DXGI_FOR);
        *self.dxgi.lock().unwrap_or_else(PoisonError::into_inner) = Arc::default();
    }

    fn avoids_dxgi(&self, now: Instant) -> bool {
        self.dxgi_avoided_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|until| now < until)
    }

    fn dxgi(&self) -> Arc<DxgiDesktopCaptureBackend> {
        Arc::clone(&self.dxgi.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(windows)]
impl DesktopCaptureBackend for WindowsDesktopCaptureBackend {
    fn capture(&self) -> Result<DesktopCapture, CaptureError> {
        if self.avoids_dxgi(Instant::now()) {
            return self
                .gdi
                .capture()
                .map(|capture| capture.with_backend(CaptureBackendKind::Fallback));
        }
        capture_with_fallback(&*self.dxgi(), &self.gdi)
    }
}

fn validate_rect(rect: PhysicalRect) -> Result<(), CaptureError> {
    if rect.width == 0 || rect.height == 0 {
        return Err(CaptureError::EmptyRegion);
    }
    rect_right(rect)?;
    rect_bottom(rect)?;
    Ok(())
}

fn rect_right(rect: PhysicalRect) -> Result<i32, CaptureError> {
    let right = i64::from(rect.x) + i64::from(rect.width);
    i32::try_from(right).map_err(|_| CaptureError::InvalidGeometry)
}

fn rect_bottom(rect: PhysicalRect) -> Result<i32, CaptureError> {
    let bottom = i64::from(rect.y) + i64::from(rect.height);
    i32::try_from(bottom).map_err(|_| CaptureError::InvalidGeometry)
}

fn intersection(
    first: PhysicalRect,
    second: PhysicalRect,
) -> Result<Option<PhysicalRect>, CaptureError> {
    let left = first.x.max(second.x);
    let top = first.y.max(second.y);
    let right = rect_right(first)?.min(rect_right(second)?);
    let bottom = rect_bottom(first)?.min(rect_bottom(second)?);
    if right <= left || bottom <= top {
        return Ok(None);
    }
    Ok(Some(PhysicalRect {
        x: left,
        y: top,
        width: u32::try_from(right - left).map_err(|_| CaptureError::InvalidGeometry)?,
        height: u32::try_from(bottom - top).map_err(|_| CaptureError::InvalidGeometry)?,
    }))
}

fn bounding_rect(
    rects: impl IntoIterator<Item = PhysicalRect>,
) -> Result<PhysicalRect, CaptureError> {
    let mut rects = rects.into_iter();
    let first = rects.next().ok_or(CaptureError::NoOutputs)?;
    let mut left = first.x;
    let mut top = first.y;
    let mut right = rect_right(first)?;
    let mut bottom = rect_bottom(first)?;
    for rect in rects {
        left = left.min(rect.x);
        top = top.min(rect.y);
        right = right.max(rect_right(rect)?);
        bottom = bottom.max(rect_bottom(rect)?);
    }
    Ok(PhysicalRect {
        x: left,
        y: top,
        width: u32::try_from(right - left).map_err(|_| CaptureError::InvalidGeometry)?,
        height: u32::try_from(bottom - top).map_err(|_| CaptureError::InvalidGeometry)?,
    })
}

fn checked_byte_len(stride: u32, height: u32) -> Result<usize, CaptureError> {
    let requested = u64::from(stride)
        .checked_mul(u64::from(height))
        .ok_or(CaptureError::InvalidGeometry)?;
    ensure_within_byte_cap(requested)?;
    usize::try_from(requested).map_err(|_| CaptureError::InvalidGeometry)
}

fn ensure_within_byte_cap(requested: u64) -> Result<(), CaptureError> {
    if requested > MAX_CAPTURE_BYTES as u64 {
        return Err(CaptureError::AllocationTooLarge {
            requested,
            limit: MAX_CAPTURE_BYTES,
        });
    }
    Ok(())
}

#[cfg(windows)]
fn next_capture_generation() -> u64 {
    CAPTURE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod protected_content_tests {
    use super::{
        CaptureBackendKind, CaptureError, CapturedOutput, DesktopCapture, DesktopCaptureBackend,
        Rotation, capture_with_fallback,
    };
    use rust_protocol::PhysicalRect;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> PhysicalRect {
        PhysicalRect {
            x,
            y,
            width,
            height,
        }
    }

    fn output(bounds: PhysicalRect, rgba: [u8; 4], protected: bool) -> CapturedOutput {
        let stride = bounds.width * 4;
        CapturedOutput::try_new_with_protection(
            bounds,
            Rotation::Identity,
            1_000,
            stride,
            rgba.into_iter()
                .cycle()
                .take(stride as usize * bounds.height as usize)
                .collect(),
            protected,
        )
        .unwrap()
    }

    #[test]
    fn all_black_primary_keeps_the_protection_flag_of_the_reporting_monitor() {
        struct TestBackend<F>(F);
        impl<F> DesktopCaptureBackend for TestBackend<F>
        where
            F: Fn() -> Result<DesktopCapture, CaptureError> + Send + Sync,
        {
            fn capture(&self) -> Result<DesktopCapture, CaptureError> {
                (self.0)()
            }
        }

        let masked = rect(0, 0, 1, 1);
        let unmasked = rect(1, 0, 1, 1);
        let mut black = output(unmasked, [0, 0, 0, 255], false);
        black.dpi_scale_milli = 1_500;
        let desktop =
            DesktopCapture::try_new(1, vec![output(masked, [0, 0, 0, 255], true), black]).unwrap();
        let primary = TestBackend(|| Ok(desktop.clone()));
        let fallback = TestBackend(|| -> Result<DesktopCapture, CaptureError> {
            panic!("protected primary should not use the fallback")
        });

        let capture = capture_with_fallback(&primary, &fallback).unwrap();

        assert_eq!(capture.backend(), CaptureBackendKind::Primary);
        assert_eq!(capture.crop(masked), Err(CaptureError::ProtectedContent));
        let preview = capture.crop_for_selection_preview(masked).unwrap();
        assert_eq!(preview.rect, masked);
        assert_eq!(preview.pixel(0, 0), Some([0, 0, 0, 255]));
        assert!(preview.display_reported_protected_content());
        let dark = capture.crop(unmasked).unwrap();
        assert_eq!(dark.pixel(0, 0), Some([0, 0, 0, 255]));
        assert!(!dark.display_reported_protected_content());
    }

    #[test]
    fn protected_content_on_one_monitor_does_not_block_another_monitor() {
        let capture = DesktopCapture::try_new(
            1,
            vec![
                output(rect(0, 0, 2, 2), [0, 0, 0, 255], true),
                output(rect(2, 0, 2, 2), [40, 50, 60, 255], false),
            ],
        )
        .unwrap();

        assert_eq!(
            capture.crop(rect(2, 0, 2, 2)).unwrap().pixel(0, 0),
            Some([40, 50, 60, 255])
        );
        assert_eq!(
            capture.crop(rect(0, 0, 2, 2)),
            Err(CaptureError::ProtectedContent)
        );
    }

    #[test]
    fn mixed_capture_keeps_pixels_and_reports_protection_only_for_its_display() {
        let capture = DesktopCapture::try_new(
            1,
            vec![
                CapturedOutput::try_new_with_protection(
                    rect(0, 0, 2, 1),
                    Rotation::Identity,
                    1_000,
                    8,
                    vec![0, 0, 0, 255, 40, 50, 60, 255],
                    true,
                )
                .unwrap(),
                output(rect(2, 0, 1, 1), [70, 80, 90, 255], false),
            ],
        )
        .unwrap();

        let mixed = capture.crop(rect(0, 0, 3, 1)).unwrap();
        assert_eq!(
            mixed.pixels,
            vec![0, 0, 0, 255, 40, 50, 60, 255, 70, 80, 90, 255]
        );
        assert!(mixed.display_reported_protected_content());

        let visible = capture.crop(rect(1, 0, 1, 1)).unwrap();
        assert!(visible.display_reported_protected_content());

        let other_display = capture.crop(rect(2, 0, 1, 1)).unwrap();
        assert!(!other_display.display_reported_protected_content());
    }

    #[test]
    fn black_crop_without_a_display_protection_flag_is_valid() {
        let bounds = rect(0, 0, 2, 2);
        let capture =
            DesktopCapture::try_new(1, vec![output(bounds, [0, 0, 0, 255], false)]).unwrap();

        let crop = capture.crop(bounds).unwrap();
        assert!(!crop.display_reported_protected_content());
    }
}
