//! A recorded take opened for playback: its manifest, every track's file and
//! where its samples start, and the markers.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use masscap_engine::manifest::Manifest;
use masscap_engine::wav::{parse_header, HEADER_LEN};
use masscap_engine::BYTES_PER_SAMPLE;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Track {
    /// 1-based, as recorded.
    pub channel: usize,
    pub name: String,
    pub path: PathBuf,
    /// Byte offset of the first sample.
    #[serde(skip)]
    pub data_offset: u64,
    /// Frames in this file (shorter files play silence after their end).
    pub frames: u64,
    /// Why this track plays silence instead, if it does.
    pub problem: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Marker {
    pub index: u32,
    /// Frame from the start of the files.
    pub frame: u64,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct Take {
    pub manifest_path: PathBuf,
    pub manifest: Manifest,
    pub sample_rate: u32,
    /// Longest track, in frames.
    pub frames: u64,
    pub tracks: Vec<Track>,
    pub markers: Vec<Marker>,
    /// Track indices grouped by the disk they were recorded to; one reader thread each.
    pub disk_groups: Vec<Vec<usize>>,
}

impl Take {
    /// Open `take.json` (or a take folder holding one).
    pub fn open(path: &Path) -> Result<Self, String> {
        let manifest_path = if path.is_dir() { path.join("take.json") } else { path.to_path_buf() };
        let manifest = Manifest::load(&manifest_path).map_err(|e| format!("cannot read {}: {e}", manifest_path.display()))?;
        if manifest.bits_per_sample != 24 {
            return Err(format!("{} bits per sample is not supported (24 only)", manifest.bits_per_sample));
        }
        let dir = manifest_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut files = manifest.files.clone();
        files.sort_by_key(|f| f.channel);

        let mut tracks = Vec::with_capacity(files.len());
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for f in &files {
            let path = manifest.locate(f, &dir);
            let (data_offset, frames, problem) = match probe(&path, manifest.sample_rate) {
                Ok((off, frames)) => (off, frames, None),
                Err(e) => (HEADER_LEN as u64, 0, Some(e)),
            };
            groups.entry(f.disk.clone()).or_default().push(tracks.len());
            tracks.push(Track { channel: f.channel, name: f.name.clone(), path, data_offset, frames, problem });
        }
        if tracks.is_empty() {
            return Err("take.json lists no files".into());
        }
        let frames = tracks.iter().map(|t| t.frames).max().unwrap_or(0);
        if frames == 0 {
            return Err("no track of this take could be read".into());
        }
        // Keep disk groups in channel order.
        let mut disk_groups: Vec<Vec<usize>> = groups.into_values().collect();
        disk_groups.sort_by_key(|g| g.first().copied().unwrap_or(0));

        let mut markers = Vec::new();
        let mut marker_dirs: Vec<PathBuf> = vec![dir.clone()];
        marker_dirs.extend(manifest.disks.iter().map(|d| PathBuf::from(&d.take_dir)));
        if let Some(text) = marker_dirs.iter().find_map(|d| std::fs::read_to_string(d.join("markers.txt")).ok()) {
            markers = parse_markers(&text);
        }

        Ok(Self { manifest_path, sample_rate: manifest.sample_rate, manifest, frames, tracks, markers, disk_groups })
    }

    pub fn title(&self) -> String {
        format!("{} / {}", self.manifest.session, self.manifest.take)
    }
}

/// Read and check a track's header. Returns (data offset, frames).
fn probe(path: &Path, rate: u32) -> Result<(u64, u64), String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open: {e}"))?;
    let mut hdr = vec![0u8; HEADER_LEN];
    f.read_exact(&mut hdr).map_err(|e| format!("cannot read header: {e}"))?;
    let h = parse_header(&hdr).ok_or("not a MASSCAP WAV header")?;
    if h.channels != 1 || h.bits_per_sample != 24 {
        return Err(format!("{} ch / {} bit, expected mono 24 bit", h.channels, h.bits_per_sample));
    }
    if h.sample_rate != rate {
        return Err(format!("{} Hz, take is {rate} Hz", h.sample_rate));
    }
    // A crash leaves the header up to 5 s stale; the bytes on disk are the truth.
    let on_disk = f.metadata().map(|m| m.len()).unwrap_or(0).saturating_sub(h.data_offset as u64);
    let bytes = if h.data_bytes == 0 || h.data_bytes > on_disk { on_disk } else { h.data_bytes };
    Ok((h.data_offset as u64, bytes / BYTES_PER_SAMPLE as u64))
}

/// `markers.txt`: `index<TAB>hh:mm:ss<TAB>frame<TAB>label` per line.
pub fn parse_markers(text: &str) -> Vec<Marker> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.splitn(4, '\t');
            let index = it.next()?.trim().parse().ok()?;
            let _hms = it.next()?;
            let frame = it.next()?.trim().parse().ok()?;
            let label = it.next().unwrap_or("").trim().to_string();
            Some(Marker { index, frame, label })
        })
        .collect()
}

/// Every `take.json` up to four folders below each root (`<root>/<session>/<take>/take.json`
/// is two), newest first. The same take recorded over several disks is listed once.
pub fn find_takes(roots: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let candidate = dir.join("take.json");
        if candidate.is_file() {
            out.push(candidate);
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                walk(&e.path(), depth - 1, out);
            }
        }
    }
    let mut all = Vec::new();
    for r in roots {
        walk(r, 4, &mut all);
    }
    let mut seen = std::collections::HashSet::new();
    let mut keyed: Vec<(String, PathBuf)> = all
        .into_iter()
        .filter_map(|p| {
            let m = Manifest::load(&p).ok()?;
            let key = format!("{}\u{0}{}", m.session, m.take);
            seen.insert(key.clone()).then_some((m.start_time.clone(), p))
        })
        .collect();
    keyed.sort_by(|a, b| b.0.cmp(&a.0));
    keyed.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_parse() {
        let m = parse_markers("1\t00:00:02\t96000\tIntro\n2\t00:01:00\t5760000\t\nbad line\n");
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].frame, 96_000);
        assert_eq!(m[0].label, "Intro");
        assert_eq!(m[1].index, 2);
    }
}
