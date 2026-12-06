use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
        GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    },
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
};

use super::CaptureError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DisplayLayout(Vec<DisplayLayoutPath>);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DisplayLayoutPath {
    source: (i32, u32, u32),
    target: (i32, u32, u32),
    position: (i32, i32),
    dimensions: (u32, u32),
    rotation: i32,
}

impl DisplayLayout {
    pub(super) fn stable_for_capture(
        before: Option<Self>,
        after: Option<Self>,
    ) -> Result<Option<Self>, CaptureError> {
        if before == after {
            Ok(before)
        } else {
            Err(CaptureError::TemporaryUnavailable(
                "the desktop layout changed during GDI capture".into(),
            ))
        }
    }
}

pub(super) fn active_layout() -> Option<DisplayLayout> {
    let (paths, modes) = query_active_config()?;
    layout_from_config(&paths, &modes)
}

pub(super) fn active_display_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    let (paths, _) = query_active_config()?;
    Some(paths)
}

fn layout_from_config(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Option<DisplayLayout> {
    if paths.is_empty() {
        return None;
    }
    let mut layout = Vec::with_capacity(paths.len());
    for path in paths {
        let source = endpoint(path.sourceInfo.adapterId, path.sourceInfo.id);
        let mode = modes.iter().find(|mode| {
            mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && endpoint(mode.adapterId, mode.id) == source
        })?;
        // The source mode tag selects this union member. Matching identities
        // also works for several cloned targets sharing the same source mode.
        let source_mode = unsafe { mode.Anonymous.sourceMode };
        if source_mode.width == 0 || source_mode.height == 0 {
            return None;
        }
        layout.push(DisplayLayoutPath {
            source,
            target: endpoint(path.targetInfo.adapterId, path.targetInfo.id),
            position: (source_mode.position.x, source_mode.position.y),
            dimensions: (source_mode.width, source_mode.height),
            rotation: path.targetInfo.rotation.0,
        });
    }
    layout.sort_unstable();
    Some(DisplayLayout(layout))
}

fn endpoint(adapter: LUID, id: u32) -> (i32, u32, u32) {
    (adapter.HighPart, adapter.LowPart, id)
}

fn query_active_config() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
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
            modes.truncate(mode_count as usize);
            return Some((paths, modes));
        }
        if result != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use windows::Win32::{
        Devices::Display::{
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_0,
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
            DISPLAYCONFIG_ROTATION_IDENTITY, DISPLAYCONFIG_ROTATION_ROTATE180,
            DISPLAYCONFIG_SOURCE_MODE,
        },
        Foundation::{LUID, POINTL},
    };

    use super::{DisplayLayout, layout_from_config};

    const SOURCE_ADAPTER: LUID = LUID {
        LowPart: 1,
        HighPart: 2,
    };
    const TARGET_ADAPTER: LUID = LUID {
        LowPart: 3,
        HighPart: 4,
    };

    fn path(source: u32, target: u32) -> DISPLAYCONFIG_PATH_INFO {
        let mut path = DISPLAYCONFIG_PATH_INFO::default();
        path.sourceInfo.adapterId = SOURCE_ADAPTER;
        path.sourceInfo.id = source;
        path.targetInfo.adapterId = TARGET_ADAPTER;
        path.targetInfo.id = target;
        path.targetInfo.rotation = DISPLAYCONFIG_ROTATION_IDENTITY;
        path
    }

    fn mode(source: u32, x: i32) -> DISPLAYCONFIG_MODE_INFO {
        DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: source,
            adapterId: SOURCE_ADAPTER,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                    width: 1_920,
                    height: 1_080,
                    position: POINTL { x, y: 0 },
                    ..Default::default()
                },
            },
        }
    }

    #[test]
    fn layout_ignores_query_order_but_tracks_geometry_rotation_and_display_identity() {
        let paths = [path(10, 20), path(11, 21)];
        let modes = [mode(10, -1_920), mode(11, 0)];
        let original = layout_from_config(&paths, &modes).unwrap();
        assert_eq!(
            layout_from_config(&[paths[1], paths[0]], &[modes[1], modes[0]]),
            Some(original.clone())
        );
        assert_ne!(
            layout_from_config(&paths, &[mode(10, 0), mode(11, -1_920)]),
            Some(original.clone())
        );
        assert_ne!(
            layout_from_config(&[path(10, 21), path(11, 20)], &modes),
            Some(original.clone())
        );
        let mut rotated = paths;
        rotated[0].targetInfo.rotation = DISPLAYCONFIG_ROTATION_ROTATE180;
        assert_ne!(layout_from_config(&rotated, &modes), Some(original));
    }

    #[test]
    fn a_capture_requires_two_equal_layout_samples_or_two_unavailable_samples() {
        let paths = [path(10, 20)];
        let before = layout_from_config(&paths, &[mode(10, 0)]).unwrap();
        let same = layout_from_config(&paths, &[mode(10, 0)]);
        let moved = layout_from_config(&paths, &[mode(10, 10)]);
        assert!(layout_from_config(&paths, &[]).is_none());
        assert!(layout_from_config(&[], &[]).is_none());
        assert_eq!(
            DisplayLayout::stable_for_capture(Some(before.clone()), same),
            Ok(Some(before.clone()))
        );
        assert!(DisplayLayout::stable_for_capture(Some(before.clone()), moved).is_err());
        assert!(DisplayLayout::stable_for_capture(Some(before.clone()), None).is_err());
        assert!(DisplayLayout::stable_for_capture(None, Some(before)).is_err());
        assert_eq!(DisplayLayout::stable_for_capture(None, None), Ok(None));
    }
}
