# MASSCAP

A pure multichannel audio recorder for Windows. Up to 300 channels from an ASIO
device into one 24-bit RF64/BWF WAV per channel, buffered aggressively in RAM,
split across several disks. Not a DAW.

Status: viability dry run. The engine, CLI and web console run against a built-in
simulated input on any platform, and against any system audio device through
Core Audio (macOS) or WASAPI (Windows). On a Mac with Dante Virtual Soundcard
that gives a real Dante test at up to 64 channels. The ASIO input compiles on
Windows but has not yet been exercised against a real card. See
`docs/ARCHITECTURE.md`.

## Layout

```
crates/engine   recorder core: input, rings, assignment, RF64 writers, take lifecycle
crates/cli      masscap-cli: disk-test, record, disks, list-devices, init
crates/web      masscap: the recorder with its web console (simple + advanced pages)
crates/play     masscap-play: playback companion, every track of a take to a multichannel output
docs/           architecture and viability assessment
```

## Build

Rust stable. On macOS/Linux the `asio` feature is unavailable; everything else
works.

```
cargo test --workspace
cargo run -p masscap-cli -- record --sim --rate 96000 --channels 300 --duration 60 \
    --dest /tmp/a --dest /tmp/b --session Test --cache-mb 4000
cargo run -p masscap -- --sim --channels 300 --rate 96000
# then open http://localhost:8080/ (simple) or http://localhost:8080/advanced

# real device, e.g. Dante Virtual Soundcard on macOS
cargo run -p masscap-cli -- list-devices
cargo run -p masscap-cli -- record --system --device "Dante Virtual Soundcard" \
    --channels 64 --duration 60 --dest /Volumes/A/MASSCAP --dest /Volumes/B/MASSCAP
```

The recorder follows the device's sample rate; channel count is capped at what
the device exposes.

Windows with ASIO (needs LLVM/clang for bindgen; the SDK is downloaded by
`asio-sys`, or set `CPAL_ASIO_DIR`):

```
powershell -File build.ps1
```

The release binaries land in `target\release\`. GitHub Actions builds the same
on every push (`.github/workflows/windows.yml`).

## Operating

1. `masscap-cli init` writes `masscap.toml` next to the exe.
2. `masscap-cli disk-test D:\MASSCAP` writes 10 GB with direct I/O, records the
   sustained rate and saves the destination. Repeat per disk.
3. `masscap-cli disks` shows free space and measured rates.
4. Start `masscap.exe` and open `http://<recorder>:8080/` in a browser. Set the
   session name; record with the big button or Ctrl+R; Space places a marker.
   Stopping needs a second press within 2 s.
5. `http://<recorder>:8080/advanced` shows every channel (meter wall or status
   matrix, click one for details), the event log, and the destination disks,
   which can also be added, removed and measured there.

The console listens on `0.0.0.0:8080` with no authentication, so anyone who can
reach that port can start and stop recordings. Use `--bind 127.0.0.1:8080` to
keep it local, or another address/port as needed. Ctrl+C stops any running take
cleanly before exiting.

The HTTP API behind the pages: `GET /api/status` (or `/api/status/stream`, SSE
at 10 Hz), `POST /api/record/start`, `/api/record/stop`, `/api/marker`
(`{"label"}`), `/api/session` (`{"name"}`), `/api/destinations` (`{"path"}`),
`/api/destinations/measure` (`{"path","test_gb"}`), `/api/use-sim`, and
`DELETE /api/destinations?path=…`.

Take folders: `<disk>\<session>\<YYYY-MM-DD_HHMMSS>\chNNN_<Name>.wav` with
`markers.txt`, `events.txt` and `take.json` on every disk that took part.

## Playback

`masscap-play` plays every track of a recorded take at once, track N to output
N (for a virtual soundcheck over Dante, say), with one track drawn as a
waveform to seek on. It is read-only on take folders and is not a mixer: no
gain or pan, just mute per track and an output offset. Like the recorder it
follows the device sample rate and refuses a take recorded at another rate.

```
cargo run --release -p masscap-play -- --root /Volumes/A/MASSCAP --root /Volumes/B/MASSCAP \
    --device "Dante Virtual Soundcard"
# then open http://localhost:8081/
```

Without `--root` it searches the destinations in `masscap.toml`. Other options:
`--take path` opens a take at start, `--offset K` plays track N on output N+K,
`--buffer SECONDS` sets the read-ahead (default 2), `--asio` uses the ASIO host,
`--null` plays into nothing (no device needed), `--list-devices` lists outputs,
`--bind` defaults to `0.0.0.0:8081` so it can run beside the recorder. Like the
recorder console it has no authentication.

In the console: pick a take, click a track to show its waveform, click or drag
on the waveform to seek, scroll to zoom. Space plays and pauses, ←/→ jump 10 s
(Shift: 1 s), M goes to the next marker from `markers.txt`. A take is found
through its `take.json`; files are looked for in the folders the manifest
records and then beside the `take.json` that was opened, so a take copied
into one folder plays too. Unreadable files play silence and are marked.

API: `GET /api/status` (or `/api/status/stream`, SSE at 10 Hz), `GET /api/takes`,
`POST /api/open` (`{"path"}`), `/api/play`, `/api/pause`, `/api/seek`
(`{"frame", "play"?}`), `/api/select` (`{"track"}`), `/api/mute`
(`{"track","on"}`), `/api/close`, and `GET /api/peaks?track=&from=&to=&px=`.

## Licence

GPL-3.0-or-later. See `LICENSE`.
