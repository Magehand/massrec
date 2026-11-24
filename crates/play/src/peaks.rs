//! Waveform overview for one track: min/max per 256 frames, built in the
//! background from the track's own file handle and kept in memory only.
//! 4 h at 96 kHz is 5.4 M blocks, about 22 MB. Any zoom level is a reduction
//! of these blocks, so drawing never touches the disk.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use masscap_engine::BYTES_PER_SAMPLE;
use parking_lot::RwLock;

pub const BLOCK_FRAMES: u64 = 256;

pub struct Peaks {
    pub track: usize,
    /// Blocks in the whole track (of the take's length).
    pub total_blocks: usize,
    /// Blocks computed so far, from the start.
    done: AtomicUsize,
    /// `[min, max]` per block, 16-bit.
    data: RwLock<Vec<[i16; 2]>>,
    cancel: AtomicBool,
    pub error: RwLock<Option<String>>,
}

impl Peaks {
    /// Start building peaks for `track` (`frames` long in the file, `take_frames` in the take).
    pub fn build(track: usize, path: Option<PathBuf>, data_offset: u64, frames: u64, take_frames: u64) -> Arc<Self> {
        let total_blocks = take_frames.div_ceil(BLOCK_FRAMES) as usize;
        let p = Arc::new(Self {
            track,
            total_blocks,
            done: AtomicUsize::new(0),
            data: RwLock::new(vec![[0, 0]; total_blocks]),
            cancel: AtomicBool::new(false),
            error: RwLock::new(None),
        });
        let Some(path) = path else {
            p.done.store(total_blocks, Ordering::Release);
            return p;
        };
        let worker = p.clone();
        let spawned = std::thread::Builder::new().name(format!("masscap-peaks-{}", track + 1)).spawn(move || {
            if let Err(e) = worker.run(&path, data_offset, frames) {
                *worker.error.write() = Some(e.to_string());
            }
            worker.done.store(worker.total_blocks, Ordering::Release);
        });
        if let Err(e) = spawned {
            *p.error.write() = Some(e.to_string());
            p.done.store(total_blocks, Ordering::Release);
        }
        p
    }

    fn run(&self, path: &PathBuf, data_offset: u64, frames: u64) -> std::io::Result<()> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(data_offset))?;
        // 4096 blocks per read: 3 MB.
        const BLOCKS_PER_READ: usize = 4096;
        let mut buf = vec![0u8; BLOCKS_PER_READ * BLOCK_FRAMES as usize * BYTES_PER_SAMPLE];
        let file_blocks = frames.div_ceil(BLOCK_FRAMES) as usize;
        let mut block = 0usize;
        let mut frames_left = frames;
        let mut local: Vec<[i16; 2]> = Vec::with_capacity(BLOCKS_PER_READ);
        while block < file_blocks.min(self.total_blocks) {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let want_frames = frames_left.min(BLOCKS_PER_READ as u64 * BLOCK_FRAMES) as usize;
            let want = want_frames * BYTES_PER_SAMPLE;
            let mut n = 0;
            while n < want {
                match f.read(&mut buf[n..want])? {
                    0 => break,
                    k => n += k,
                }
            }
            let got_frames = n / BYTES_PER_SAMPLE;
            if got_frames == 0 {
                break;
            }
            local.clear();
            for chunk in buf[..got_frames * BYTES_PER_SAMPLE].chunks(BLOCK_FRAMES as usize * BYTES_PER_SAMPLE) {
                let (mut lo, mut hi) = (i32::MAX, i32::MIN);
                for b in chunk.as_chunks::<3>().0 {
                    let s = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                    lo = lo.min(s);
                    hi = hi.max(s);
                }
                local.push([(lo >> 8) as i16, (hi >> 8) as i16]);
            }
            {
                let mut d = self.data.write();
                let end = (block + local.len()).min(self.total_blocks);
                d[block..end].copy_from_slice(&local[..end - block]);
            }
            block += local.len();
            self.done.store(block.min(self.total_blocks), Ordering::Release);
            frames_left = frames_left.saturating_sub(got_frames as u64);
            if got_frames < want_frames {
                break;
            }
        }
        Ok(())
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Fraction built, 0..=1.
    pub fn progress(&self) -> f64 {
        if self.total_blocks == 0 {
            1.0
        } else {
            self.done.load(Ordering::Acquire) as f64 / self.total_blocks as f64
        }
    }

    /// `px` columns covering frames `from..to`, each `[min, max]` (16-bit full
    /// scale). Columns not built yet are `[0, 0]`.
    pub fn columns(&self, from: u64, to: u64, px: usize) -> Vec<[i16; 2]> {
        let px = px.clamp(1, 8192);
        let to = to.max(from + 1);
        let d = self.data.read();
        let done = self.done.load(Ordering::Acquire).min(d.len());
        let span = (to - from) as f64;
        (0..px)
            .map(|c| {
                let a = from as f64 + span * c as f64 / px as f64;
                let b = from as f64 + span * (c + 1) as f64 / px as f64;
                let ba = (a / BLOCK_FRAMES as f64).floor() as usize;
                let bb = ((b / BLOCK_FRAMES as f64).ceil() as usize).max(ba + 1).min(done);
                if ba >= bb {
                    return [0, 0];
                }
                let mut lo = i16::MAX;
                let mut hi = i16::MIN;
                for p in &d[ba..bb] {
                    lo = lo.min(p[0]);
                    hi = hi.max(p[1]);
                }
                [lo, hi]
            })
            .collect()
    }
}

impl Drop for Peaks {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};

    #[test]
    fn builds_min_max_and_reduces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.raw");
        // 1024 frames: first half +1000·256, second half −2000·256 (in 24-bit units).
        let mut f = File::create(&path).unwrap();
        f.write_all(&[9u8; 16]).unwrap(); // fake header
        for i in 0..1024 {
            let v: i32 = if i < 512 { 1000 << 8 } else { -(2000 << 8) };
            f.write_all(&v.to_le_bytes()[..3]).unwrap();
        }
        drop(f);
        let p = Peaks::build(0, Some(path), 16, 1024, 1024);
        let t0 = Instant::now();
        while p.progress() < 1.0 {
            assert!(t0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(p.error.read().is_none());
        let cols = p.columns(0, 1024, 2);
        assert_eq!(cols, vec![[1000, 1000], [-2000, -2000]]);
        let one = p.columns(0, 1024, 1);
        assert_eq!(one, vec![[-2000, 1000]]);
    }
}
