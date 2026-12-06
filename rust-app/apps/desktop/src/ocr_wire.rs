use std::sync::Arc;

use base64::{display::Base64Display, engine::general_purpose::STANDARD};
use rust_platform_windows::screen_capture::RgbaFrame;
use rust_protocol::{OcrLanguagePolicy, OcrPixelFormat, RequestId};
use serde::{Serialize, Serializer};

/// Wire-compatible with `OcrWorkerCommand::Recognize`. The pipe writer
/// encodes bytes directly from the shared frame.
#[derive(Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub(crate) enum OcrCaptureCommand {
    Recognize {
        request_id: RequestId,
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: OcrPixelFormat,
        language_policy: OcrLanguagePolicy,
        #[serde(serialize_with = "serialize_pixels")]
        rgba_base64: Arc<RgbaFrame>,
    },
}

impl OcrCaptureCommand {
    pub(crate) fn new(
        request_id: RequestId,
        language_policy: OcrLanguagePolicy,
        frame: Arc<RgbaFrame>,
    ) -> Self {
        Self::Recognize {
            request_id,
            width: frame.rect.width,
            height: frame.rect.height,
            stride: frame.stride,
            pixel_format: OcrPixelFormat::Rgba8,
            language_policy,
            rgba_base64: frame,
        }
    }
}

fn serialize_pixels<S: Serializer>(frame: &RgbaFrame, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&Base64Display::new(&frame.pixels, &STANDARD))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use rust_protocol::{OcrWorkerCommand, PhysicalRect};

    use super::*;

    #[test]
    fn streamed_capture_matches_the_worker_command_including_base64_tail() {
        let request_id = RequestId::new();
        let frame = Arc::new(
            RgbaFrame::try_new(
                PhysicalRect {
                    x: -40,
                    y: 80,
                    width: 431,
                    height: 1,
                },
                1724,
                (0..1724).map(|i| (i % 251) as u8).collect(),
            )
            .unwrap(),
        );
        let language_policy = OcrLanguagePolicy::Prefer(vec!["en".into(), "ru".into()]);
        let streamed = OcrCaptureCommand::new(request_id, language_policy.clone(), frame.clone());
        let mut bytes = Vec::new();
        serde_json::to_writer(&mut bytes, &streamed).unwrap();
        let expected = OcrWorkerCommand::Recognize {
            request_id,
            width: 431,
            height: 1,
            stride: 1724,
            language_policy,
            pixel_format: OcrPixelFormat::Rgba8,
            rgba_base64: STANDARD.encode(&frame.pixels),
        };
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
        let decoded: OcrWorkerCommand = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, expected);
    }
}
