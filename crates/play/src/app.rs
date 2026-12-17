//! Server state: the open take, its player and output, the waveform track and its peaks.
//!
//! Lock order: `open_lock`, then `running`, then `player`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};

use crate::audio_thread::AudioThread;
use crate::output::{Output, OutputChoice, OutputInfo, Running};
use crate::peaks::Peaks;
use crate::player::{Buffering, Player};
use crate::take::{find_takes, Take};

/// Tracks whose peaks stay in memory after the waveform moves on.
const PEAKS_KEPT: usize = 4;

pub struct Settings {
    pub output: OutputChoice,
    /// Track `i` plays on output `i + offset`.
    pub offset: usize,
    pub buffering: Buffering,
    /// Folders searched for takes (destination roots).
    pub roots: Vec<PathBuf>,
}

/// What `/api/open` did with a path.
pub enum Opened {
    Take,
    /// A folder without a `take.json`: it is now searched, and holds this many takes.
    Folder(usize),
}

pub struct App {
    pub settings: Settings,
    open_lock: Mutex<()>,
    running: Mutex<Option<Running>>,
    player: RwLock<Option<Arc<Player>>>,
    out_info: RwLock<Option<OutputInfo>>,
    selected: AtomicUsize,
    peaks: Mutex<Vec<Arc<Peaks>>>,
    error: RwLock<Option<String>>,
    /// Folders searched for takes: the configured roots plus folders opened since.
    roots: RwLock<Vec<PathBuf>>,
    /// Bumped whenever the take, output or track list changes, so streams resend it.
    pub info_version: AtomicU64,
    /// Opens and closes the output device (see `audio_thread`).
    audio: AudioThread,
}

impl App {
    pub fn new(settings: Settings) -> Self {
        Self {
            roots: RwLock::new(settings.roots.clone()),
            settings,
            open_lock: Mutex::new(()),
            running: Mutex::new(None),
            player: RwLock::new(None),
            out_info: RwLock::new(None),
            selected: AtomicUsize::new(0),
            peaks: Mutex::new(Vec::new()),
            error: RwLock::new(None),
            info_version: AtomicU64::new(1),
            audio: AudioThread::spawn(),
        }
    }

    pub fn player(&self) -> Option<Arc<Player>> {
        self.player.read().clone()
    }

    pub fn set_error(&self, e: Option<String>) {
        if let Some(e) = &e {
            log::error!("{e}");
        }
        *self.error.write() = e;
    }

    /// Open a take (its `take.json` or folder) and park it at the start, paused.
    ///
    /// A folder without a `take.json` is searched for takes below it and added to
    /// the searched folders; when it holds exactly one take, that take is opened.
    pub fn open(self: &Arc<Self>, path: &Path) -> Result<Opened, String> {
        let (me, path) = (self.clone(), path.to_path_buf());
        self.audio.call(move || me.open_here(&path))?
    }

    fn open_here(&self, path: &Path) -> Result<Opened, String> {
        let _g = self.open_lock.lock();
        let r = self.open_path(path);
        self.info_version.fetch_add(1, Ordering::Relaxed);
        match &r {
            Ok(_) => self.set_error(None),
            Err(e) => self.set_error(Some(e.clone())),
        }
        r
    }

    fn open_path(&self, path: &Path) -> Result<Opened, String> {
        if !path.is_dir() || path.join("take.json").is_file() {
            return self.open_locked(path).map(|()| Opened::Take);
        }
        let found = find_takes(&[path.to_path_buf()]);
        if found.is_empty() {
            return Err(format!("no take.json in {} or the folders below it", path.display()));
        }
        {
            let mut roots = self.roots.write();
            if !roots.iter().any(|r| r == path) {
                roots.push(path.to_path_buf());
            }
        }
        if let [only] = found.as_slice() {
            return self.open_locked(only).map(|()| Opened::Take);
        }
        Ok(Opened::Folder(found.len()))
    }

    fn open_locked(&self, path: &Path) -> Result<(), String> {
        let take = Arc::new(Take::open(path)?);
        self.close_locked();

        let mut choice = self.settings.output.clone();
        if let OutputChoice::Null { channels, .. } = &mut choice {
            if *channels == 0 {
                *channels = take.tracks.len() + self.settings.offset;
            }
        }
        let mut output = Output::open(&choice)?;
        output.check_rate(take.sample_rate)?;
        let info = output.info().clone();
        let playable = info.channels.saturating_sub(self.settings.offset).min(take.tracks.len());
        if playable < take.tracks.len() {
            log::warn!("{} has {} outputs: tracks {}..{} are not heard", info.name, info.channels, playable + 1, take.tracks.len());
        }
        let (player, renderer) = Player::new(take.clone(), self.settings.buffering, self.settings.offset);
        let running = output.start(renderer)?;
        player.seek(0, false)?;
        log::info!("opened {} ({} tracks, {} Hz) on {}", take.title(), take.tracks.len(), take.sample_rate, info.name);

        *self.running.lock() = Some(running);
        *self.player.write() = Some(Arc::new(player));
        *self.out_info.write() = Some(info);
        self.selected.store(0, Ordering::Relaxed);
        self.set_error(None);
        self.peaks_for(0);
        Ok(())
    }

    fn close_locked(&self) {
        // Stop the output first (it owns the renderer), then the readers.
        *self.running.lock() = None;
        *self.player.write() = None;
        *self.out_info.write() = None;
        self.peaks.lock().clear();
    }

    pub fn close(self: &Arc<Self>) {
        let me = self.clone();
        let _ = self.audio.call(move || {
            let _g = me.open_lock.lock();
            me.close_locked();
            me.info_version.fetch_add(1, Ordering::Relaxed);
        });
    }

    pub fn select(&self, track: usize) -> Result<(), String> {
        let p = self.player().ok_or("no take open")?;
        if track >= p.take.tracks.len() {
            return Err(format!("no track {}", track + 1));
        }
        self.selected.store(track, Ordering::Relaxed);
        self.peaks_for(track);
        Ok(())
    }

    pub fn selected(&self) -> usize {
        self.selected.load(Ordering::Relaxed)
    }

    /// Cached or newly started peaks for `track` of the open take.
    pub fn peaks_for(&self, track: usize) -> Option<Arc<Peaks>> {
        let p = self.player()?;
        let t = p.take.tracks.get(track)?;
        let mut cache = self.peaks.lock();
        if let Some(i) = cache.iter().position(|x| x.track == track) {
            let hit = cache.remove(i);
            cache.push(hit.clone());
            return Some(hit);
        }
        let path = t.problem.is_none().then(|| t.path.clone());
        let built = Peaks::build(track, path, t.data_offset, t.frames, p.take.frames);
        cache.push(built.clone());
        if cache.len() > PEAKS_KEPT {
            cache.remove(0);
        }
        Some(built)
    }

    pub fn takes(&self) -> Vec<Value> {
        find_takes(&self.roots.read())
            .into_iter()
            .filter_map(|p| {
                let m = masscap_engine::manifest::Manifest::load(&p).ok()?;
                let secs = m.frames.map(|f| f as f64 / m.sample_rate.max(1) as f64);
                Some(json!({ "path": p.display().to_string(), "session": m.session, "take": m.take, "channels": m.channels, "sample_rate": m.sample_rate, "seconds": secs, "start_time": m.start_time }))
            })
            .collect()
    }

    /// Rarely changing facts about the open take and output.
    pub fn info(&self) -> Value {
        let Some(p) = self.player() else {
            return json!({ "open": false, "roots": *self.roots.read() });
        };
        let t = &p.take;
        let out = self.out_info.read().clone();
        json!({
            "open": true,
            "title": t.title(),
            "session": t.manifest.session,
            "take": t.manifest.take,
            "path": t.manifest_path.display().to_string(),
            "sample_rate": t.sample_rate,
            "frames": t.frames,
            "tracks": t.tracks,
            "markers": t.markers,
            "disks": t.disk_groups.len(),
            "offset": self.settings.offset,
            "output": out.map(|o| json!({ "name": o.name, "channels": o.channels, "sample_rate": o.sample_rate })),
            "roots": *self.roots.read(),
        })
    }

    /// The fast-changing part, sent on every stream tick.
    pub fn status(&self) -> Value {
        let err = self.error.read().clone();
        let Some(p) = self.player() else {
            return json!({ "open": false, "error": err });
        };
        let sel = self.selected();
        let peaks_progress = self.peaks.lock().iter().find(|x| x.track == sel).map(|x| x.progress()).unwrap_or(0.0);
        let meters: Vec<Value> = p.meters.read().iter().map(|m| json!([round1(m.peak_dbfs), round1(m.hold_dbfs)])).collect();
        json!({
            "open": true,
            "state": p.state(),
            "position": p.position(),
            "frames": p.shared.total,
            "underruns": p.underruns(),
            "read_bps": p.read_bps.load(Ordering::Relaxed),
            "buffered_seconds": (p.buffered_seconds() * 10.0).round() / 10.0,
            "selected": sel,
            "peaks_progress": peaks_progress,
            "muted": p.muted(),
            "meters": meters,
            "error": err,
        })
    }

    pub fn shutdown(self: &Arc<Self>) {
        self.close();
    }
}

fn round1(v: f32) -> f64 {
    (v as f64 * 10.0).round() / 10.0
}
