use std::{mem::size_of, num::NonZeroU32, sync::OnceLock};

use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
        QueryDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
};

/// The DXGI GDI name identifies the CCD source. SDR white belongs to its target.
/// If a cloned source has conflicting targets, keep the legacy DXGI conversion.
pub(super) fn sdr_white_level(device_name: &[u16; 32]) -> Option<NonZeroU32> {
    let device_name = wide_name(device_name)?;
    let mut matched = None;
    for path in active_display_paths()? {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // Each request header is the first field of its SDK repr(C) packet.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0
            || wide_name(&source.viewGdiDeviceName) != Some(device_name)
        {
            continue;
        }
        let mut target = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            SDRWhiteLevel: 0,
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } != 0 {
            return None;
        }
        let white = NonZeroU32::new(target.SDRWhiteLevel)?;
        if matched.is_some_and(|previous| previous != white) {
            return None;
        }
        matched = Some(white);
    }
    matched
}

fn wide_name(buffer: &[u16; 32]) -> Option<&[u16]> {
    let end = buffer.iter().position(|&unit| unit == 0)?;
    (end > 0).then_some(&buffer[..end])
}

fn active_display_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    // The topology can change between measuring and filling its buffers.
    for _ in 0..3 {
        let mut path_count = 0;
        let mut mode_count = 0;
        if unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        } != ERROR_SUCCESS
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // The sizes above describe the allocated buffers. No topology ID is
        // allowed with QDC_ONLY_ACTIVE_PATHS.
        let result = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if result == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            return Some(paths);
        }
        if result != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }
    None
}

/// Converts compositor FP16 scRGB into the existing opaque SDR RGBA8 format.
pub(super) struct ScrgbToSrgb {
    exposure: f32,
    srgb: &'static [u8; LUT_SIZE],
}

const LUT_SIZE: usize = 4096;

impl ScrgbToSrgb {
    pub(super) fn new(sdr_white: NonZeroU32) -> Self {
        static SRGB: OnceLock<[u8; LUT_SIZE]> = OnceLock::new();
        Self {
            // CCD supplies the SDR white multiplier of nominal 80 nits × 1000.
            exposure: 1000.0 / sdr_white.get() as f32,
            srgb: SRGB.get_or_init(|| {
                std::array::from_fn(|index| {
                    let linear = index as f32 / (LUT_SIZE - 1) as f32;
                    let gamma = if linear <= 0.003_130_8 {
                        12.92 * linear
                    } else {
                        1.055 * linear.powf(1.0 / 2.4) - 0.055
                    };
                    (255.0 * gamma).round() as u8
                })
            }),
        }
    }

    pub(super) fn convert_row(&self, source: &[u8], target: &mut [u8]) {
        for (src, dst) in source.chunks_exact(8).zip(target.chunks_exact_mut(4)) {
            let linear = [0, 2, 4].map(|offset| {
                nonnegative_half(u16::from_le_bytes([src[offset], src[offset + 1]])) * self.exposure
            });
            // Reserve ten percent of linear SDR range for highlights. Apply a
            // common gain so the shoulder does not clip the channels separately.
            let peak = linear[0].max(linear[1]).max(linear[2]);
            let gain = if peak <= 0.9 {
                1.0
            } else {
                let excess = peak - 0.9;
                (0.9 + 0.1 * excess / (excess + 0.1)) / peak
            };
            for (dst, channel) in dst[..3].iter_mut().zip(linear) {
                let index = ((channel * gain).clamp(0.0, 1.0) * (LUT_SIZE - 1) as f32).round();
                *dst = self.srgb[index as usize];
            }
            dst[3] = 255;
        }
    }
}

fn nonnegative_half(bits: u16) -> f32 {
    let exponent = u32::from((bits >> 10) & 0x1f);
    let fraction = u32::from(bits & 0x03ff);
    // Negative scRGB channels are outside the SDR sRGB gamut. Invalid half
    // values must not enter the color transform.
    if bits & 0x8000 != 0 || exponent == 0x1f {
        0.0
    } else if exponent == 0 {
        fraction as f32 * (1.0 / 16_777_216.0)
    } else {
        f32::from_bits(((exponent + 112) << 23) | (fraction << 13))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::{ScrgbToSrgb, nonnegative_half};

    #[test]
    fn scrgb_converts_channel_order_and_relative_sdr_white() {
        let transform = ScrgbToSrgb::new(NonZeroU32::new(2_000).unwrap());
        let source = [0x00, 0x3c, 0x00, 0x38, 0x00, 0x30, 0x00, 0x00];
        let mut output = [0_u8; 4];
        transform.convert_row(&source, &mut output);
        assert_eq!(output, [188, 137, 71, 255]);
    }

    #[test]
    fn scrgb_shoulder_retains_a_visible_step_above_sdr_white() {
        let transform = ScrgbToSrgb::new(NonZeroU32::new(2_000).unwrap());
        let source = [
            0x00, 0x40, 0x00, 0x40, 0x00, 0x40, 0x00, 0x3c, 0x00, 0x44, 0x00, 0x44, 0x00, 0x44,
            0x00, 0x3c,
        ];
        let mut output = [0_u8; 8];
        transform.convert_row(&source, &mut output);
        assert_eq!(output, [249, 249, 249, 255, 254, 254, 254, 255]);
    }

    #[test]
    fn negative_and_invalid_scrgb_components_are_black() {
        assert_eq!(nonnegative_half(0xbc00), 0.0);
        assert_eq!(nonnegative_half(0x7c00), 0.0);
        assert_eq!(nonnegative_half(0x7e00), 0.0);
        assert_eq!(nonnegative_half(1), 2_f32.powi(-24));
    }
}
