//! Playback core.
//!
//! ```text
//!  reader thread per disk ──push_bytes──▶ ring per track ──read──▶ render() in the output callback
//!  (files, Producers)                     (cache::ring)           (Consumers, unpack, route)
//! ```
//!
//! Every track always plays the same frame. The callback either takes `n`
//! frames from every ring or, if any ring holds fewer, outputs silence for all
//! of them and counts an underrun (a stall keeps alignment; a per-channel short
//! read would not).
//!
//! Seek, with only the callback ever moving a read cursor:
//! 1. `seek()` stores the target, sets SEEKING and bumps `gen`.
//! 2. Each reader stops pushing and acks `gen`.
//! 3. The callback, once every reader has acked, empties every ring and acks.
//! 4. Readers seek their files to the target and prefill, then report ready.
//! 5. `seek()` sets the position and the previous play/pause state.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use masscap_engine::cache::{ring, Consumer, Producer, RingStats};
use masscap_engine::config::Thresholds;
use masscap_engine::meter::{FeedState, Meters, PeakHold};
use masscap_engine::BYTES_PER_SAMPLE;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;

use crate::take::Take;

pub const PAUSED: u8 = 0;
pub const PLAYING: u8 = 1;
pub const SEEKING: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PlayState {
    Paused,
    Playing,
    Seeking,
}

/// Buffering, in seconds of audio per track.
#[derive(Clone, Copy, Debug)]
pub struct Buffering {
    /// Ring capacity.
    pub ring_seconds: f64,
    /// Readers top a ring up whenever it holds less than this.
    pub ahead_seconds: f64,
    /// Filled on every track before playback resumes after a seek.
    pub prefill_seconds: f64,
}

impl Default for Buffering {
    fn default() -> Self {
        Self { ring_seconds: 3.0, ahead_seconds: 2.0, prefill_seconds: 0.5 }
    }
}

/// State shared between the callback, the readers and the control side.
pub struct Shared {
    pub state: AtomicU8,
    gen: AtomicU64,
    target: AtomicU64,
    cb_ack: AtomicU64,
    /// Next frame the callback will play.
    pub position: AtomicU64,
    pub total: u64,
    pub underruns: AtomicU64,
    pub bytes_read: AtomicU64,
    muted: Vec<AtomicBool>,
    reader_ack: Vec<AtomicU64>,
    reader_ready: Vec<AtomicU64>,
    shutdown: AtomicBool,
    pub meters: Meters,
}

impl Shared {
    fn new(tracks: usize, readers: usize, total: u64) -> Self {
        Self {
            state: AtomicU8::new(SEEKING),
            gen: AtomicU64::new(0),
            target: AtomicU64::new(0),
            cb_ack: AtomicU64::new(0),
            position: AtomicU64::new(0),
            total,
            underruns: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            muted: (0..tracks).map(|_| AtomicBool::new(false)).collect(),
            reader_ack: (0..readers).map(|_| AtomicU64::new(0)).collect(),
            reader_ready: (0..readers).map(|_| AtomicU64::new(0)).collect(),
            shutdown: AtomicBool::new(false),
            meters: Meters::new(tracks, &Thresholds::default()),
        }
    }
}

// ---- render (output callback side) ------------------------------------------------

/// Everything the output callback owns. Never allocates once warmed up to the
/// device's block size, never locks, never touches a file.
pub struct Renderer {
    shared: Arc<Shared>,
    consumers: Vec<Consumer>,
    /// Track `i` plays on output `i + offset`.
    offset: usize,
    bytes: Vec<u8>,
    samples: Vec<i32>,
    feed: FeedState,
}

impl Renderer {
    /// Fill `out` (planar, `out_channels` × `frames`) with the next block.
    /// Returns the take frames played into the start of `out` as (first frame, count),
    /// or `None` for a silent block (paused, seeking, underrun).
    pub fn render(&mut self, frames: usize, out_channels: usize, out: &mut [i32]) -> Option<(u64, usize)> {
        debug_assert!(out.len() >= out_channels * frames);
        out[..out_channels * frames].fill(0);
        let sh = &*self.shared;
        let state = sh.state.load(Ordering::Acquire);
        if state == SEEKING {
            let gen = sh.gen.load(Ordering::Acquire);
            if sh.cb_ack.load(Ordering::Relaxed) != gen && sh.reader_ack.iter().all(|a| a.load(Ordering::Acquire) == gen) {
                for c in self.consumers.iter_mut() {
                    let n = c.available();
                    c.skip(n);
                }
                sh.cb_ack.store(gen, Ordering::Release);
            }
            return None;
        }
        if state != PLAYING {
            return None;
        }
        let pos = sh.position.load(Ordering::Acquire);
        let n = (frames as u64).min(sh.total.saturating_sub(pos)) as usize;
        if n == 0 {
            end_reached(sh);
            return None;
        }
        let need = n * BYTES_PER_SAMPLE;
        if self.consumers.iter().any(|c| c.available() < need) {
            sh.underruns.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if self.bytes.len() < need {
            self.bytes.resize(need, 0);
            self.samples.resize(n, 0);
        }
        for (i, c) in self.consumers.iter_mut().enumerate() {
            c.read(&mut self.bytes[..need]);
            for (f, s) in self.samples[..n].iter_mut().enumerate() {
                let b = &self.bytes[f * 3..f * 3 + 3];
                *s = (i32::from_le_bytes([0, b[0], b[1], b[2]])) >> 8;
            }
            sh.meters.feed(i, &self.samples[..n], pos, &mut self.feed);
            let o = i + self.offset;
            if o < out_channels && !sh.muted[i].load(Ordering::Relaxed) {
                out[o * frames..o * frames + n].copy_from_slice(&self.samples[..n]);
            }
        }
        sh.position.store(pos + n as u64, Ordering::Release);
        if pos + n as u64 >= sh.total {
            end_reached(sh);
        }
        Some((pos, n))
    }
}

/// Pause at the end of the take. Only PLAYING becomes PAUSED: a seek may have
/// set SEEKING since this block started, and overwriting it would leave the
/// seek waiting for an acknowledgement that never comes.
fn end_reached(sh: &Shared) {
    let _ = sh.state.compare_exchange(PLAYING, PAUSED, Ordering::AcqRel, Ordering::Acquire);
}

// ---- readers ---------------------------------------------------------------------------

struct ReaderTrack {
    file: Option<File>,
    data_offset: u64,
    frames: u64,
    /// Next frame to push.
    pos: u64,
    producer: Producer,
}

struct Reader {
    id: usize,
    shared: Arc<Shared>,
    tracks: Vec<ReaderTrack>,
    ahead_bytes: usize,
    prefill_bytes: usize,
    chunk: Vec<u8>,
}

/// Largest single read per track.
const MAX_CHUNK: usize = 1 << 20;

impl Reader {
    fn run(mut self) {
        let sh = self.shared.clone();
        let mut my_gen = u64::MAX;
        let mut ready = false;
        while !sh.shutdown.load(Ordering::Acquire) {
            let gen = sh.gen.load(Ordering::Acquire);
            if gen != my_gen {
                // Stop pushing, ack, and wait for the callback to empty the rings.
                sh.reader_ack[self.id].store(gen, Ordering::Release);
                let mut superseded = false;
                while sh.cb_ack.load(Ordering::Acquire) != gen {
                    if sh.shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    if sh.gen.load(Ordering::Acquire) != gen {
                        superseded = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(500));
                }
                if superseded {
                    continue;
                }
                let target = sh.target.load(Ordering::Acquire);
                for t in self.tracks.iter_mut() {
                    t.pos = target;
                }
                my_gen = gen;
                ready = false;
            }
            let worked = self.fill_pass();
            if !ready && self.tracks.iter().all(|t| t.producer.len() >= self.prefill_bytes || t.pos >= sh.total) {
                ready = true;
                sh.reader_ready[self.id].store(my_gen, Ordering::Release);
            }
            if !worked {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// One read for every track below the read-ahead mark. Returns whether anything was pushed.
    fn fill_pass(&mut self) -> bool {
        let total = self.shared.total;
        let mut worked = false;
        for t in self.tracks.iter_mut() {
            if t.pos >= total || t.producer.len() >= self.ahead_bytes {
                continue;
            }
            let room = t.producer.free().min(MAX_CHUNK) / BYTES_PER_SAMPLE;
            let frames = (room as u64).min(total - t.pos) as usize;
            if frames == 0 {
                continue;
            }
            let buf = &mut self.chunk[..frames * BYTES_PER_SAMPLE];
            // Bytes that exist in the file; the rest (past its end, or no file) is silence.
            let from_file = t.frames.saturating_sub(t.pos).min(frames as u64) as usize * BYTES_PER_SAMPLE;
            let mut got = 0;
            if from_file > 0 {
                if let Some(f) = t.file.as_mut() {
                    let off = t.data_offset + t.pos * BYTES_PER_SAMPLE as u64;
                    if f.seek(SeekFrom::Start(off)).is_ok() {
                        got = read_full(f, &mut buf[..from_file]);
                    }
                }
            }
            buf[got..].fill(0);
            self.shared.bytes_read.fetch_add(got as u64, Ordering::Relaxed);
            t.producer.push_bytes(buf);
            t.pos += frames as u64;
            worked = true;
        }
        worked
    }
}

fn read_full(f: &mut File, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n - n % BYTES_PER_SAMPLE
}

// ---- player (control side) ---------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
pub struct TrackMeter {
    pub peak_dbfs: f32,
    pub hold_dbfs: f32,
}

/// One open take: rings, readers and the shared state. The output owns the [`Renderer`].
pub struct Player {
    pub take: Arc<Take>,
    pub shared: Arc<Shared>,
    readers: Vec<JoinHandle<()>>,
    monitor: Option<JoinHandle<()>>,
    ring_stats: Vec<RingStats>,
    seek_lock: Mutex<()>,
    pub meters: Arc<RwLock<Vec<TrackMeter>>>,
    pub read_bps: Arc<AtomicU64>,
}

impl Player {
    /// Build rings and start readers. The returned renderer must be driven by an output.
    pub fn new(take: Arc<Take>, buffering: Buffering, offset: usize) -> (Self, Renderer) {
        let rate = take.sample_rate as f64;
        let bytes_for = |s: f64| ((s * rate) as usize).max(1024) * BYTES_PER_SAMPLE;
        let ring_bytes = bytes_for(buffering.ring_seconds);
        let ahead_bytes = bytes_for(buffering.ahead_seconds).min(ring_bytes);
        let prefill_bytes = bytes_for(buffering.prefill_seconds).min(ahead_bytes);

        let shared = Arc::new(Shared::new(take.tracks.len(), take.disk_groups.len(), take.frames));
        let mut producers: Vec<Option<Producer>> = Vec::new();
        let mut consumers = Vec::new();
        let mut ring_stats = Vec::new();
        for _ in &take.tracks {
            let (p, c) = ring(ring_bytes);
            ring_stats.push(p.stats());
            producers.push(Some(p));
            consumers.push(c);
        }
        let mut readers = Vec::new();
        for (id, group) in take.disk_groups.iter().enumerate() {
            let tracks = group
                .iter()
                .map(|&i| {
                    let t = &take.tracks[i];
                    let file = if t.problem.is_none() { File::open(&t.path).ok() } else { None };
                    ReaderTrack { file, data_offset: t.data_offset, frames: t.frames, pos: 0, producer: producers[i].take().expect("track in one group") }
                })
                .collect();
            let r = Reader { id, shared: shared.clone(), tracks, ahead_bytes, prefill_bytes, chunk: vec![0; MAX_CHUNK] };
            readers.push(std::thread::Builder::new().name(format!("masscap-read-{id}")).spawn(move || r.run()).expect("spawn reader"));
        }

        let meters = Arc::new(RwLock::new(vec![TrackMeter { peak_dbfs: -144.0, hold_dbfs: -144.0 }; take.tracks.len()]));
        let read_bps = Arc::new(AtomicU64::new(0));
        let monitor = {
            let shared = shared.clone();
            let meters = meters.clone();
            let read_bps = read_bps.clone();
            std::thread::Builder::new()
                .name("masscap-play-monitor".into())
                .spawn(move || monitor(shared, meters, read_bps))
                .expect("spawn monitor")
        };

        let renderer = Renderer { shared: shared.clone(), consumers, offset, bytes: vec![0; 8192 * 3], samples: vec![0; 8192], feed: FeedState::new(take.tracks.len()) };
        let player = Self { take, shared, readers, monitor: Some(monitor), ring_stats, seek_lock: Mutex::new(()), meters, read_bps };
        (player, renderer)
    }

    pub fn state(&self) -> PlayState {
        match self.shared.state.load(Ordering::Acquire) {
            PLAYING => PlayState::Playing,
            SEEKING => PlayState::Seeking,
            _ => PlayState::Paused,
        }
    }

    pub fn position(&self) -> u64 {
        self.shared.position.load(Ordering::Acquire)
    }

    pub fn play(&self) {
        let _g = self.seek_lock.lock();
        if self.position() >= self.shared.total {
            drop(_g);
            let _ = self.seek(0, true);
            return;
        }
        let _ = self.shared.state.compare_exchange(PAUSED, PLAYING, Ordering::AcqRel, Ordering::Acquire);
    }

    pub fn pause(&self) {
        let _g = self.seek_lock.lock();
        let _ = self.shared.state.compare_exchange(PLAYING, PAUSED, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Move every track to `frame`. Blocks until the readers have prefilled
    /// (tens of ms on an SSD). `play` chooses the state afterwards.
    pub fn seek(&self, frame: u64, play: bool) -> Result<(), String> {
        let _g = self.seek_lock.lock();
        let sh = &*self.shared;
        let frame = frame.min(sh.total);
        sh.target.store(frame, Ordering::Release);
        sh.state.store(SEEKING, Ordering::Release);
        let gen = sh.gen.fetch_add(1, Ordering::AcqRel) + 1;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if sh.reader_ready.iter().all(|r| r.load(Ordering::Acquire) == gen) {
                break;
            }
            if Instant::now() > deadline {
                let why = if sh.cb_ack.load(Ordering::Acquire) != gen { "the output is not running" } else { "the disks did not deliver in time" };
                // Leave it seeking: a later seek or play retries.
                return Err(format!("seek timed out: {why}"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        sh.position.store(frame, Ordering::Release);
        sh.state.store(if play && frame < sh.total { PLAYING } else { PAUSED }, Ordering::Release);
        Ok(())
    }

    /// Whether playback should resume after a seek requested now.
    pub fn is_playing(&self) -> bool {
        self.shared.state.load(Ordering::Acquire) == PLAYING
    }

    pub fn set_muted(&self, track: usize, on: bool) -> bool {
        match self.shared.muted.get(track) {
            Some(m) => {
                m.store(on, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    pub fn muted(&self) -> Vec<bool> {
        self.shared.muted.iter().map(|m| m.load(Ordering::Relaxed)).collect()
    }

    /// Seconds buffered on the emptiest track.
    pub fn buffered_seconds(&self) -> f64 {
        let min = self.ring_stats.iter().map(|s| s.len()).min().unwrap_or(0);
        min as f64 / BYTES_PER_SAMPLE as f64 / self.take.sample_rate as f64
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        for h in self.readers.drain(..) {
            let _ = h.join();
        }
        if let Some(h) = self.monitor.take() {
            let _ = h.join();
        }
    }
}

/// 30 Hz: meters with peak hold, and the disk read rate.
fn monitor(shared: Arc<Shared>, meters: Arc<RwLock<Vec<TrackMeter>>>, read_bps: Arc<AtomicU64>) {
    let n = shared.meters.channels();
    let mut holds = vec![PeakHold::default(); n];
    let mut last_bytes = 0u64;
    let mut last_t = Instant::now();
    let mut rate_acc = (0u64, Duration::ZERO);
    while !shared.shutdown.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(33));
        let now = Instant::now();
        let playing = shared.state.load(Ordering::Acquire) == PLAYING;
        let mut v = Vec::with_capacity(n);
        for ch in 0..n {
            let (peak, _rms, _clips, _last) = shared.meters.take_interval(ch);
            let peak = if playing { peak } else { -144.0 };
            let hold = holds[ch].update(peak, now);
            v.push(TrackMeter { peak_dbfs: peak, hold_dbfs: hold });
        }
        *meters.write() = v;
        let b = shared.bytes_read.load(Ordering::Relaxed);
        rate_acc.0 += b - last_bytes;
        rate_acc.1 += now - last_t;
        last_bytes = b;
        last_t = now;
        if rate_acc.1 >= Duration::from_millis(500) {
            read_bps.store((rate_acc.0 as f64 / rate_acc.1.as_secs_f64()) as u64, Ordering::Relaxed);
            rate_acc = (0, Duration::ZERO);
        }
    }
}
