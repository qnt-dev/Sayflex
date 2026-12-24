use std::{cell::Cell, rc::Rc, sync::Mutex};

use i_slint_renderer_skia::{SkiaRenderer, SkiaSharedContext};
use rust_platform_windows::screen_capture::RgbaFrame;
use slint::{
    ComponentHandle, Image, Model, ModelRc, PhysicalSize, Rgba8Pixel, SharedPixelBuffer, VecModel,
    Window, WindowSize,
    platform::{Platform, PlatformError, Renderer, WindowAdapter, WindowEvent},
};

use crate::{
    ScreenBlockOverlay, ScreenConnectorOverlay, ScreenImageExportWindow, ScreenTranslationWindow,
    screen_result::ScreenResultSnapshot,
    screen_result_view::{apply_snapshot, has_exported_translation},
    screen_translation::result_or_panic,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenImageExportKind {
    Original,
    Translated,
}

impl ScreenImageExportKind {
    pub(crate) fn from_ui(value: &str) -> Option<Self> {
        match value {
            "original" => Some(Self::Original),
            "translated" => Some(Self::Translated),
            _ => None,
        }
    }

    pub(crate) fn file_suffix(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Translated => "translated",
        }
    }
}

/// CPU data copied from the current ON IMAGE projection. The shared pixel
/// buffer holds the full image and can be passed to the export thread.
pub(crate) struct ImageProjection {
    image: SharedPixelBuffer<Rgba8Pixel>,
    blocks: Vec<ScreenBlockOverlay>,
    paint_blocks: Vec<ScreenBlockOverlay>,
    connectors: Vec<ScreenConnectorOverlay>,
    logical_width: f32,
    logical_height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OverlayCoverage {
    pub(crate) applied: usize,
    pub(crate) attached: usize,
    pub(crate) total: usize,
}

pub(crate) struct TranslatedImage {
    pub(crate) frame: RgbaFrame,
    pub(crate) coverage: OverlayCoverage,
}

impl ImageProjection {
    pub(crate) fn from_window(window: &ScreenTranslationWindow) -> Result<Self, String> {
        Self::from_window_if_visible(window)?
            .ok_or_else(|| "No translated label can be drawn on this image".to_owned())
    }

    fn from_window_if_visible(window: &ScreenTranslationWindow) -> Result<Option<Self>, String> {
        let blocks = window.get_screen_blocks().iter().collect::<Vec<_>>();
        if !blocks.iter().any(has_exported_translation) {
            return Ok(None);
        }
        let background = if window.get_screen_use_repaired_image() {
            window.get_screen_repaired_image()
        } else {
            window.get_screen_crop_image()
        };
        let image = background
            .to_rgba8()
            .ok_or_else(|| "The original image pixels are unavailable".to_owned())?;
        Ok(Some(Self {
            image,
            blocks,
            paint_blocks: window.get_screen_paint_blocks().iter().collect(),
            connectors: window.get_screen_connectors().iter().collect(),
            logical_width: window.get_screen_image_content_width(),
            logical_height: window.get_screen_image_content_height(),
        }))
    }
}

#[cfg(test)]
pub(crate) fn render_translated_frame(
    snapshot: &ScreenResultSnapshot,
    displayed_projection: Option<ImageProjection>,
) -> Result<TranslatedImage, String> {
    render_translated_frame_if_visible(snapshot, displayed_projection)?
        .ok_or_else(|| "No translated label can be drawn on this image".to_owned())
}

/// Runs on a fresh export thread. An empty placement can be explained before
/// opening the file chooser. A successful raster is ready to write as-is.
pub(crate) fn render_translated_frame_if_visible(
    snapshot: &ScreenResultSnapshot,
    displayed_projection: Option<ImageProjection>,
) -> Result<Option<TranslatedImage>, String> {
    result_or_panic("Drawing the translated image failed unexpectedly", || {
        draw_translated_frame(snapshot, displayed_projection)
    })
}

fn draw_translated_frame(
    snapshot: &ScreenResultSnapshot,
    displayed_projection: Option<ImageProjection>,
) -> Result<Option<TranslatedImage>, String> {
    // Several pinned windows can request export. Drawing their full-resolution
    // frames in parallel would multiply the peak memory required by Skia.
    static RASTERIZER: Mutex<()> = Mutex::new(());
    let _rendering = RASTERIZER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let crop = snapshot
        .crop
        .as_deref()
        .ok_or_else(|| "The original image pixels are unavailable".to_owned())?;
    // This platform is installed on the save thread and has no event-loop
    // proxy. The desktop keeps its renderer and its window on the UI thread.
    slint::platform::set_platform(Box::new(ExportPlatform(SkiaSharedContext::default())))
        .map_err(|error| error.to_string())?;
    let projection = match displayed_projection {
        Some(displayed) => displayed,
        None => {
            let window = ScreenTranslationWindow::new().map_err(|error| error.to_string())?;
            window.set_screen_view_mode(3);
            apply_snapshot(&window, snapshot, None)?;
            let Some(projection) = ImageProjection::from_window_if_visible(&window)? else {
                return Ok(None);
            };
            projection
        }
    };
    if (projection.image.width(), projection.image.height()) != (crop.rect.width, crop.rect.height)
        || !projection.logical_width.is_finite()
        || !projection.logical_height.is_finite()
        || projection.logical_width <= 0.
        || projection.logical_height <= 0.
    {
        return Err("The translated canvas does not match the captured image".to_owned());
    }
    let coverage = OverlayCoverage {
        applied: projection
            .blocks
            .iter()
            .filter(|row| has_exported_translation(row))
            .count(),
        attached: projection
            .blocks
            .iter()
            .filter(|row| has_exported_translation(row) && row.callout && !row.replace_source)
            .count(),
        total: projection.blocks.len(),
    };

    let output = ScreenImageExportWindow::new().map_err(|error| error.to_string())?;
    output.set_logical_width(projection.logical_width);
    output.set_logical_height(projection.logical_height);
    output.set_image(Image::from_rgba8(projection.image));
    output.set_blocks(ModelRc::new(VecModel::from(projection.blocks)));
    output.set_paint_blocks(ModelRc::new(VecModel::from(projection.paint_blocks)));
    output.set_connectors(ModelRc::new(VecModel::from(projection.connectors)));
    output
        .window()
        .set_size(PhysicalSize::new(crop.rect.width, crop.rect.height));
    output.show().map_err(|error| error.to_string())?;
    let rendered = output
        .window()
        .take_snapshot()
        .map_err(|error| error.to_string())?;
    if (rendered.width(), rendered.height()) != (crop.rect.width, crop.rect.height) {
        return Err("The exported image did not keep the capture dimensions".to_owned());
    }
    let frame = RgbaFrame::try_new(crop.rect, crop.rect.width * 4, rendered.as_bytes().to_vec())
        .map_err(|error| error.to_string())?;
    Ok(Some(TranslatedImage { frame, coverage }))
}

struct ExportPlatform(SkiaSharedContext);

impl Platform for ExportPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let window: Rc<ExportWindowAdapter> = Rc::new_cyclic(|handle| ExportWindowAdapter {
            window: Window::new(handle.clone() as _),
            size: Cell::new(PhysicalSize::new(1, 1)),
            renderer: SkiaRenderer::default_software(&self.0),
        });
        Ok(window)
    }
}

struct ExportWindowAdapter {
    window: Window,
    size: Cell<PhysicalSize>,
    renderer: SkiaRenderer,
}

impl WindowAdapter for ExportWindowAdapter {
    fn window(&self) -> &Window {
        &self.window
    }

    fn size(&self) -> PhysicalSize {
        self.size.get()
    }

    fn set_size(&self, size: WindowSize) {
        self.size.set(size.to_physical(1.));
        self.window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(1.),
        });
    }

    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rust_protocol::{PhysicalRect, RequestId};
    use slint::Color;

    use super::*;

    #[test]
    fn translated_export_checks_actual_placement_before_requesting_a_path() {
        use crate::screen_result::ScreenResultBlockSnapshot;
        use rust_protocol::{BlockCompletion, PhysicalPoint, PhysicalQuad, ScreenBlockId};

        let rect = |x, y, width, height| PhysicalRect {
            x,
            y,
            width,
            height,
        };
        let crop_rect = rect(0, 0, 96, 128);
        let pixels = (0..128)
            .flat_map(|y| {
                (0..96).flat_map(move |x| {
                    if y < 72 {
                        [30, (x + y) as u8, 170, 255]
                    } else {
                        [255; 4]
                    }
                })
            })
            .collect();
        let block = |source: &str, translation: &str, bounds, quad| ScreenResultBlockSnapshot {
            block_id: ScreenBlockId::from(source),
            source: source.into(),
            translation: translation.into(),
            completion: BlockCompletion::Completed,
            failure_message: None,
            bounds,
            fragments: vec![bounds],
            quad,
            fragment_quads: quad.into_iter().collect(),
            confidence_milli: 970,
            ocr_readings_disagree: false,
        };
        let tilted = PhysicalQuad {
            points: [(30, 27), (80, 40), (74, 63), (24, 50)].map(|(x, y)| PhysicalPoint { x, y }),
        };
        let mut snapshot = ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id: RequestId::new(),
            capture_id: RequestId::new(),
            revision: 1,
            crop: Some(Arc::new(
                RgbaFrame::try_new(crop_rect, 96 * 4, pixels).unwrap(),
            )),
            crop_rect,
            blocks: vec![
                block("RGB", "RGB", rect(20, 16, 64, 36), None),
                block("light", "Свет", rect(24, 27, 56, 36), Some(tilted)),
            ],
            context: Default::default(),
            created_unix_ms: 0,
            expires_unix_ms: 60_000,
        };
        let render = |snapshot| {
            std::thread::spawn(move || render_translated_frame_if_visible(&snapshot, None))
                .join()
                .unwrap()
                .unwrap()
        };
        // The tilted word overlaps RGB. The graphic has no room for a side caption.
        assert!(render(snapshot.clone()).is_none());
        let mut unchanged = snapshot.clone();
        unchanged.blocks[1].translation = "light".into();
        assert!(render(unchanged).is_none());

        snapshot
            .blocks
            .push(block("Status", "Да", rect(8, 92, 72, 22), None));
        let image = render(snapshot).expect("a separate drawable row makes export available");
        assert_eq!(
            image.coverage,
            OverlayCoverage {
                applied: 1,
                attached: 0,
                total: 3,
            }
        );
        assert_eq!(image.frame.rect, crop_rect);
        assert_eq!(image.frame.pixel(40, 36), Some([30, 76, 170, 255]));
        assert!((88..121).any(|y| (5..88).any(|x| image.frame.pixel(x, y).unwrap()[0] < 160)));
    }

    #[test]
    fn png_raster_covers_the_full_capture_with_the_same_labels_and_angles() {
        i_slint_backend_testing::init_no_event_loop();
        let rect = PhysicalRect {
            x: -290,
            y: 40,
            width: 384,
            height: 271,
        };
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(rect.width, rect.height);
        pixels.make_mut_slice().fill([255, 255, 255, 255].into());
        pixels.make_mut_slice()[(rect.width * rect.height - 1) as usize] = [0, 255, 0, 255].into();
        let capture = RgbaFrame::try_new(rect, rect.width * 4, pixels.as_bytes().to_vec()).unwrap();
        let snapshot = ScreenResultSnapshot {
            source_uncertain: false,
            route_capabilities: None,
            unavailable_provider: None,
            request_id: RequestId::new(),
            capture_id: RequestId::new(),
            revision: 5,
            crop: Some(Arc::new(capture)),
            crop_rect: rect,
            blocks: Vec::new(),
            context: Default::default(),
            created_unix_ms: 0,
            expires_unix_ms: 60_000,
        };
        let black = Color::from_rgb_u8(0, 0, 0);
        let row = |y, angle| ScreenBlockOverlay {
            translation: "Проверка текста".into(),
            x: 6.,
            y,
            width: 114.,
            height: 25.,
            font_size: 13.,
            font_weight: 560,
            angle,
            ink: black,
            copy_ready: true,
            replace_source: true,
            placed: true,
            ..Default::default()
        };
        let window = ScreenTranslationWindow::new().unwrap();
        window.set_screen_crop_image(Image::from_rgba8(pixels));
        window.set_screen_image_content_width(180.);
        window.set_screen_image_content_height(130.);
        let unchanged = ScreenBlockOverlay {
            placed: false,
            ..row(64., 0.)
        };
        window.set_screen_blocks(ModelRc::new(VecModel::from(vec![
            row(12., 0.),
            unchanged,
            row(97., 11.),
            ScreenBlockOverlay {
                block_id: "attached".into(),
                translation: "Да".into(),
                x: 140.,
                width: 36.,
                callout: true,
                replace_source: false,
                plate: Color::from_rgb_u8(255, 255, 255),
                ..row(60., 0.)
            },
        ])));
        window.set_screen_connectors(ModelRc::new(VecModel::from(vec![ScreenConnectorOverlay {
            block_id: "attached".into(),
            start_x: 124.,
            start_y: 69.,
            end_x: 140.,
            end_y: 69.,
            ink: black,
        }])));
        window.set_screen_selected_block(0);
        let mut paint = window
            .get_screen_blocks()
            .iter()
            .enumerate()
            .map(|(index, mut row)| {
                row.logical_index = index as i32;
                row
            })
            .collect::<Vec<_>>();
        paint[0].translation = "Проверка".into();
        paint.push(ScreenBlockOverlay {
            translation: "текста".into(),
            secondary_line: true,
            x: 122.,
            y: 41.,
            width: 55.,
            ..paint[0].clone()
        });
        window.set_screen_paint_blocks(ModelRc::new(VecModel::from(paint)));
        let visible = ImageProjection::from_window(&window).unwrap();
        let rendered =
            std::thread::spawn(move || render_translated_frame(&snapshot, Some(visible)))
                .join()
                .unwrap()
                .unwrap();

        assert_eq!(
            rendered.coverage,
            OverlayCoverage {
                applied: 3,
                attached: 1,
                total: 4
            }
        );
        let frame = rendered.frame;
        assert_eq!(frame.rect, rect);
        assert_eq!(
            frame.pixel(rect.width - 1, rect.height - 1),
            Some([0, 255, 0, 255])
        );
        assert_eq!(frame.pixel(0, 0), Some([255, 255, 255, 255]));
        assert!(
            (144..147).any(|y| frame.pixel(277, y).is_some_and(|p| p[0] < 128)),
            "the exported connector must use the label's logical scale"
        );
        assert_eq!(frame.pixel(277, 138), Some([255, 255, 255, 255]));
        assert!(
            (90..128).any(|y| (266..370).any(|x| frame.pixel(x, y).is_some_and(|p| p[0] < 64))),
            "a second piece of the same logical block must reach the rasterizer"
        );
        let has_ink = |top, bottom| {
            (top..bottom)
                .any(|y| (12..255).any(|x| frame.pixel(x, y).is_some_and(|pixel| pixel[0] < 64)))
        };
        assert!(has_ink(25, 70), "the upper translated label must be drawn");
        assert!(
            has_ink(200, 264),
            "the lower angled label beyond the viewport must be drawn"
        );
        assert_eq!(window.get_screen_selected_block(), 0);
    }
}

#[cfg(test)]
mod saved_fixture;
