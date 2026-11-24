//! `take.json`: the manifest written into every take folder, and read back by
//! the playback companion.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub take: String,
    pub session: String,
    pub start_time: String,
    pub end_time: Option<String>,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub channels: usize,
    pub preroll_frames: u64,
    /// Frames per file once the take has stopped; `None` while recording (or after a crash).
    pub frames: Option<u64>,
    pub stop_reason: Option<String>,
    pub disks: Vec<ManifestDisk>,
    pub files: Vec<ManifestFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestDisk {
    /// Destination root, e.g. `D:\MASSCAP`.
    pub path: String,
    /// This disk's folder for the take.
    pub take_dir: String,
    /// 1-based.
    pub first_channel: usize,
    pub count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestFile {
    /// 1-based.
    pub channel: usize,
    pub name: String,
    /// Destination root holding the file (matches a `ManifestDisk::path`).
    pub disk: String,
    /// File name inside that disk's take folder.
    pub file: String,
}

impl Manifest {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }

    /// Where `f` should be. Tries the folder recorded for its disk, then the
    /// folder `take.json` was read from (a take copied off the recorder into
    /// one folder). Returns the recorded location when neither exists.
    pub fn locate(&self, f: &ManifestFile, manifest_dir: &Path) -> PathBuf {
        let recorded = self.disks.iter().find(|d| d.path == f.disk).map(|d| PathBuf::from(&d.take_dir).join(&f.file));
        if let Some(p) = recorded.as_ref().filter(|p| p.exists()) {
            return p.clone();
        }
        let beside = manifest_dir.join(&f.file);
        if beside.exists() {
            return beside;
        }
        recorded.unwrap_or(beside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(dir_a: &Path) -> Manifest {
        Manifest {
            take: "2026-11-22_093012".into(),
            session: "Sunday".into(),
            start_time: "2026-11-22T09:30:12+01:00".into(),
            end_time: None,
            sample_rate: 48_000,
            bits_per_sample: 24,
            channels: 2,
            preroll_frames: 0,
            frames: Some(10),
            stop_reason: None,
            disks: vec![ManifestDisk { path: "A".into(), take_dir: dir_a.display().to_string(), first_channel: 1, count: 2 }],
            files: vec![ManifestFile { channel: 1, name: "Kick".into(), disk: "A".into(), file: "ch001_Kick.wav".into() }],
        }
    }

    #[test]
    fn roundtrip_and_locate() {
        let rec = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let m = sample(rec.path());
        let back: Manifest = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back.files[0].file, "ch001_Kick.wav");
        // Neither exists: the recorded location.
        assert_eq!(back.locate(&back.files[0], copy.path()), rec.path().join("ch001_Kick.wav"));
        // Only a copy beside take.json exists.
        std::fs::write(copy.path().join("ch001_Kick.wav"), b"x").unwrap();
        assert_eq!(back.locate(&back.files[0], copy.path()), copy.path().join("ch001_Kick.wav"));
        // The recorded one wins when present.
        std::fs::write(rec.path().join("ch001_Kick.wav"), b"x").unwrap();
        assert_eq!(back.locate(&back.files[0], copy.path()), rec.path().join("ch001_Kick.wav"));
    }
}
