//! Cross-process witness for the inspect-only partial recovery replay.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

use rust_protocol::{PhysicalRect, RequestId, ScreenBlockId};
use serde::{Deserialize, Serialize};

use super::PartialResume;
use crate::screen_result::ScreenResultSnapshot;

pub(super) enum CrashStage {
    Produce(PathBuf),
    Held,
    Reopen(Witness),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Witness {
    pid: u32,
    capture_id: RequestId,
    block_ids: Vec<ScreenBlockId>,
    accepted_id: ScreenBlockId,
    crop_rect: PhysicalRect,
    created_unix_ms: u64,
    pixel_hash: u64,
    ocr_hash: u64,
    translated_hash: u64,
}

// Both processes run the same executable. Keep text and pixels out of receipts.
fn fingerprint<T: Hash + ?Sized>(value: &T) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

impl Witness {
    fn from_snapshot(
        snapshot: &ScreenResultSnapshot,
        accepted_id: &ScreenBlockId,
        text: &str,
    ) -> Result<Self, String> {
        let crop = snapshot.crop.as_ref().ok_or("crash replay crop missing")?;
        let ocr = snapshot
            .blocks
            .iter()
            .map(|b| {
                (
                    &b.block_id,
                    &b.source,
                    b.bounds,
                    &b.fragments,
                    b.quad,
                    &b.fragment_quads,
                    b.confidence_milli,
                    b.ocr_readings_disagree,
                )
            })
            .collect::<Vec<_>>();
        Ok(Self {
            pid: std::process::id(),
            capture_id: snapshot.capture_id,
            block_ids: snapshot.blocks.iter().map(|b| b.block_id.clone()).collect(),
            accepted_id: accepted_id.clone(),
            crop_rect: snapshot.crop_rect,
            created_unix_ms: snapshot.created_unix_ms,
            pixel_hash: fingerprint(crop.pixels.as_slice()),
            ocr_hash: fingerprint(&serde_json::to_vec(&ocr).map_err(|e| e.to_string())?),
            translated_hash: fingerprint(text),
        })
    }

    pub(super) fn write(
        path: &Path,
        snapshot: &ScreenResultSnapshot,
        id: &ScreenBlockId,
        text: &str,
    ) -> Result<(), String> {
        let witness = Self::from_snapshot(snapshot, id, text)?;
        let pending = path.with_extension("tmp");
        std::fs::write(
            &pending,
            serde_json::to_vec(&witness).map_err(|e| e.to_string())?,
        )
        .and_then(|()| std::fs::rename(pending, path))
        .map_err(|e| e.to_string())
    }

    pub(super) fn verify_restored(
        &self,
        snapshot: &ScreenResultSnapshot,
    ) -> Result<(ScreenBlockId, String), String> {
        let text = snapshot
            .blocks
            .iter()
            .find(|b| b.block_id == self.accepted_id)
            .and_then(|b| b.copyable_translation())
            .ok_or("reopened crash checkpoint lost the accepted row")?;
        let actual = Self::from_snapshot(snapshot, &self.accepted_id, text)?;
        if actual.pid == self.pid
            || actual.capture_id != self.capture_id
            || actual.block_ids != self.block_ids
            || actual.crop_rect != self.crop_rect
            || actual.created_unix_ms != self.created_unix_ms
            || actual.pixel_hash != self.pixel_hash
            || actual.ocr_hash != self.ocr_hash
            || actual.translated_hash != self.translated_hash
        {
            return Err(
                "reopened crash checkpoint does not match the producer's visible partial".into(),
            );
        }
        Ok((self.accepted_id.clone(), text.to_owned()))
    }
}

impl PartialResume {
    pub(super) fn from_environment(output: &Path) -> Result<Option<Self>, String> {
        let enabled = std::env::var_os("SAYFLEX_SCREEN_REPLAY_PARTIAL_RESUME").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let Some(stage) = std::env::var_os("SAYFLEX_SCREEN_REPLAY_CRASH_STAGE") else {
            return Ok(enabled.then(Self::default));
        };
        if !enabled {
            return Err("crash replay requires the partial-resume scenario".into());
        }
        let path = output.join("crash-visible.json");
        let mut resume = Self::default();
        resume.crash = Some(match stage.to_str() {
            Some("produce") if !path.exists() => CrashStage::Produce(path),
            Some("reopen") => {
                let witness: Witness = serde_json::from_reader(std::fs::File::open(path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
                if witness.pid == std::process::id() || witness.block_ids.len() < 2 || !witness.block_ids.contains(&witness.accepted_id) {
                    return Err("invalid crash witness for a new process".into());
                }
                resume.original = Some(witness.capture_id);
                resume.input.clone_from(&witness.block_ids);
                resume.restoring = true;
                CrashStage::Reopen(witness)
            }
            _ => return Err("crash stage must be produce in a fresh output directory, or reopen with its witness".into()),
        });
        Ok(Some(resume))
    }

    pub(crate) fn reopening_capture(&self) -> Option<RequestId> {
        match &self.crash {
            Some(CrashStage::Reopen(witness)) => Some(witness.capture_id),
            _ => None,
        }
    }
}
