//! MASSCAP playback companion: plays every track of a recorded take at once,
//! track N to output N, with one track drawn as a waveform for seeking.
//! Read-only on the take folders. Not a mixer.

// Index loops over parallel per-track arrays are the clearest form here (as in the engine);
// handlers return a ready HTTP response as their error.
#![allow(clippy::needless_range_loop, clippy::result_large_err)]

pub mod api;
pub mod app;
pub mod audio_thread;
pub mod output;
pub mod peaks;
pub mod player;
pub mod take;
