#![allow(clippy::field_reassign_with_default)]
//! Playback end to end: synthetic take on two "disks" → readers → rings →
//! renderer, checked sample by sample through repeated seeks. And a take
//! recorded by the real engine opens.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use masscap_engine::manifest::{Manifest, ManifestDisk, ManifestFile};
use masscap_engine::wav::{build_header, WavSpec};
use masscap_play::player::{Buffering, PlayState, Player};
use masscap_play::take::Take;

const RATE: u32 = 48_000;
const TRACKS: usize = 6;
const FRAMES: u64 = 3 * RATE as u64; // 3 s
const SHORT_TRACK: usize = 4; // this one ends after 1 s
const MISSING_TRACK: usize = 5; // listed but absent

/// Sample `n` of track `c`: unique per (track, frame) within 16 bits of frame.
fn value(c: usize, n: u64) -> i32 {
    (((c as i32) + 1) << 16) | (n % 65_536) as i32
}

fn write_track(path: &Path, c: usize, frames: u64) {
    let spec = WavSpec {
        sample_rate: RATE,
        channels: 1,
        bits_per_sample: 24,
        description: String::new(),
        originator: "test".into(),
        originator_reference: String::new(),
        start_time: Local.with_ymd_and_hms(2026, 11, 22, 9, 30, 0).unwrap(),
    };
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    f.write_all(&build_header(&spec, frames * 3)).unwrap();
    for n in 0..frames {
        f.write_all(&value(c, n).to_le_bytes()[..3]).unwrap();
    }
}

fn make_take(a: &Path, b: &Path) -> std::path::PathBuf {
    let mut files = Vec::new();
    for c in 0..TRACKS {
        let (root, dir) = if c < 3 { ("A", a) } else { ("B", b) };
        let name = format!("ch{:03}_T{}.wav", c + 1, c + 1);
        if c != MISSING_TRACK {
            let frames = if c == SHORT_TRACK { RATE as u64 } else { FRAMES };
            write_track(&dir.join(&name), c, frames);
        }
        files.push(ManifestFile { channel: c + 1, name: format!("T{}", c + 1), disk: root.into(), file: name });
    }
    let m = Manifest {
        take: "2026-11-22_093000".into(),
        session: "Test".into(),
        start_time: "2026-11-22T09:30:00+01:00".into(),
        end_time: None,
        sample_rate: RATE,
        bits_per_sample: 24,
        channels: TRACKS,
        preroll_frames: 0,
        frames: Some(FRAMES),
        stop_reason: None,
        disks: vec![
            ManifestDisk { path: "A".into(), take_dir: a.display().to_string(), first_channel: 1, count: 3 },
            ManifestDisk { path: "B".into(), take_dir: b.display().to_string(), first_channel: 4, count: 3 },
        ],
        files,
    };
    let json = serde_json::to_string_pretty(&m).unwrap();
    std::fs::write(a.join("take.json"), &json).unwrap();
    std::fs::write(b.join("take.json"), &json).unwrap();
    std::fs::write(a.join("markers.txt"), "1\t00:00:01\t48000\tOne\n").unwrap();
    a.join("take.json")
}

#[test]
fn take_opens_with_groups_markers_and_problems() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let take = Take::open(&make_take(a.path(), b.path())).unwrap();
    assert_eq!(take.frames, FRAMES);
    assert_eq!(take.tracks.len(), TRACKS);
    assert_eq!(take.disk_groups, vec![vec![0, 1, 2], vec![3, 4, 5]]);
    assert_eq!(take.tracks[SHORT_TRACK].frames, RATE as u64);
    assert!(take.tracks[MISSING_TRACK].problem.is_some());
    assert_eq!(take.markers.len(), 1);
    assert_eq!(take.markers[0].frame, 48_000);
}

#[test]
fn every_channel_plays_the_right_frame_through_seeks() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let take = Arc::new(Take::open(&make_take(a.path(), b.path())).unwrap());
    let buffering = Buffering { ring_seconds: 0.3, ahead_seconds: 0.2, prefill_seconds: 0.05 };
    let offset = 1;
    let out_ch = TRACKS + offset;
    let (player, mut renderer) = Player::new(take, buffering, offset);

    // The "device": render as fast as the readers allow and check every played block.
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let checker = std::thread::spawn(move || {
        const BLOCK: usize = 480;
        let mut out = vec![0i32; out_ch * BLOCK];
        let mut checked = 0u64;
        while !stop2.load(Ordering::Acquire) {
            if let Some((before, played)) = renderer.render(BLOCK, out_ch, &mut out) {
                for c in 0..TRACKS {
                    for i in 0..played {
                        let n = before + i as u64;
                        let want = if c == MISSING_TRACK || (c == SHORT_TRACK && n >= RATE as u64) { 0 } else { value(c, n) };
                        let got = out[(c + offset) * BLOCK + i];
                        assert_eq!(got, want, "track {c} frame {n}");
                    }
                }
                assert!(out[..BLOCK].iter().all(|&s| s == 0), "output 0 is below the offset and stays silent");
                checked += played as u64;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        checked
    });

    player.seek(0, true).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    for &target in &[100_000u64, 7, 47_990, 140_000, 3, 120_001] {
        player.seek(target, true).unwrap();
        assert!(player.position() >= target);
        std::thread::sleep(Duration::from_millis(40));
    }
    // Play to the end: it pauses itself there.
    player.seek(FRAMES - 2_000, true).unwrap();
    let t0 = Instant::now();
    while player.state() != PlayState::Paused {
        assert!(t0.elapsed() < Duration::from_secs(5), "did not stop at the end");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(player.position(), FRAMES);

    stop.store(true, Ordering::Release);
    let checked = checker.join().unwrap();
    assert!(checked > 10_000, "only {checked} frames were played and checked");
}

/// A take written by the real recorder engine (simulated input, two disks) opens,
/// with every track readable, one length, both disks as reader groups and the marker.
#[test]
fn opens_a_take_recorded_by_the_engine() {
    use masscap_engine::config::{Config, Destination, InputKind};
    use masscap_engine::input::sim::{SimConfig, SimInput, SimScenario};
    use masscap_engine::{Engine, RecordState};

    const CH: usize = 8;
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let mut c = Config::default();
    c.session = "PlayTest".into();
    c.input = InputKind::Sim;
    c.channels = CH;
    c.sim_sample_rate = RATE;
    c.preroll_seconds = 0.2;
    c.cache_bytes = Some(32 * 1024 * 1024);
    c.block_bytes = 12_288 * 4;
    c.destinations = [a.path(), b.path()]
        .iter()
        .map(|p| Destination { path: p.to_path_buf(), volume_serial: String::new(), throughput_bps: Some(400_000_000), measured_at: None })
        .collect();
    let sim = SimInput::new(SimConfig { sample_rate: RATE, channels: CH, block_frames: 256, realtime: true, stop_after_frames: None, scenario: SimScenario { silent: vec![], clipping: vec![], hot: vec![] } });
    let engine = Engine::new(c, Box::new(sim)).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    engine.start_take();
    let wait = |want: RecordState| {
        let t0 = Instant::now();
        while engine.status().state != want {
            assert!(t0.elapsed() < Duration::from_secs(10), "engine never reached {want:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait(RecordState::Recording);
    std::thread::sleep(Duration::from_millis(500));
    engine.mark("here");
    std::thread::sleep(Duration::from_millis(500));
    engine.stop_take();
    wait(RecordState::Idle);
    engine.shutdown();

    let session = b.path().join("PlayTest");
    let take_dir = std::fs::read_dir(&session).unwrap().next().unwrap().unwrap().path();
    // Open from the second disk's copy of take.json.
    let take = Take::open(&take_dir).unwrap();
    assert_eq!(take.tracks.len(), CH);
    assert_eq!(take.sample_rate, RATE);
    assert_eq!(take.disk_groups.len(), 2);
    assert!(take.tracks.iter().all(|t| t.problem.is_none()), "{:?}", take.tracks.iter().map(|t| &t.problem).collect::<Vec<_>>());
    assert!(take.tracks.iter().all(|t| t.frames == take.frames));
    assert_eq!(Some(take.frames), take.manifest.frames);
    assert_eq!(take.markers.len(), 1);
    assert_eq!(take.markers[0].label, "here");
    assert!(take.markers[0].frame > 0 && take.markers[0].frame < take.frames);
}
