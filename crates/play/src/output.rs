//! Where rendered audio goes: a cpal output device (Core Audio, WASAPI, ASIO),
//! or a null output that runs the renderer on a timer (tests, machines without
//! an interface).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Data, SampleFormat, StreamConfig};
use masscap_engine::input::cpal_input::{device_name, host, HostKind};

use crate::player::Renderer;

#[derive(Clone, Debug)]
pub enum OutputChoice {
    /// A device on the system host or ASIO; empty name = default output.
    Device { kind: HostKind, name: String },
    /// No device: render at real time into nothing.
    Null { sample_rate: Option<u32>, channels: usize },
}

#[derive(Clone, Debug)]
pub struct OutputInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: usize,
}

/// An opened (not yet running) output.
pub enum Output {
    Cpal { device: cpal::Device, info: OutputInfo, format: SampleFormat },
    Null { info: OutputInfo, rate_follows_take: bool },
}

/// A running output; dropping it stops the audio.
pub enum Running {
    Cpal(cpal::Stream),
    Null { stop: Arc<AtomicBool>, handle: Option<JoinHandle<()>> },
}

impl Drop for Running {
    fn drop(&mut self) {
        match self {
            Running::Cpal(s) => {
                let _ = s.pause();
            }
            Running::Null { stop, handle } => {
                stop.store(true, Ordering::Release);
                if let Some(h) = handle.take() {
                    let _ = h.join();
                }
            }
        }
    }
}

impl Output {
    pub fn open(choice: &OutputChoice) -> Result<Self, String> {
        match choice {
            OutputChoice::Null { sample_rate, channels } => Ok(Output::Null {
                info: OutputInfo { name: "Null output".into(), sample_rate: sample_rate.unwrap_or(0), channels: *channels },
                rate_follows_take: sample_rate.is_none(),
            }),
            OutputChoice::Device { kind, name } => {
                let host = host(*kind).map_err(|e| e.to_string())?;
                let device = if name.trim().is_empty() {
                    host.default_output_device().ok_or("no default output device")?
                } else {
                    host.output_devices()
                        .map_err(|e| e.to_string())?
                        .find(|d| device_name(d).as_deref() == Some(name.as_str()))
                        .ok_or_else(|| format!("output device '{name}' not found"))?
                };
                let supported = device.default_output_config().map_err(|e| e.to_string())?;
                // Open every output the driver has.
                let channels = device
                    .supported_output_configs()
                    .map(|it| it.map(|c| c.channels()).max().unwrap_or(supported.channels()))
                    .unwrap_or(supported.channels());
                let format = supported.sample_format();
                match format {
                    SampleFormat::I32 | SampleFormat::I24 | SampleFormat::I16 | SampleFormat::F32 => {}
                    other => return Err(format!("unsupported output sample format {other:?}")),
                }
                let info = OutputInfo { name: device_name(&device).unwrap_or_else(|| "Audio device".into()), sample_rate: supported.sample_rate(), channels: channels as usize };
                Ok(Output::Cpal { device, info, format })
            }
        }
    }

    pub fn info(&self) -> &OutputInfo {
        match self {
            Output::Cpal { info, .. } | Output::Null { info, .. } => info,
        }
    }

    /// Like the recorder, never set the device rate: a take at another rate is refused.
    pub fn check_rate(&mut self, take_rate: u32) -> Result<(), String> {
        match self {
            Output::Null { info, rate_follows_take: true } => {
                info.sample_rate = take_rate;
                Ok(())
            }
            _ => {
                let dev = self.info().sample_rate;
                if dev == take_rate {
                    Ok(())
                } else {
                    Err(format!("the take is {take_rate} Hz but {} runs at {dev} Hz; set the device (or the Dante network) to {take_rate} Hz", self.info().name))
                }
            }
        }
    }

    pub fn start(&self, mut renderer: Renderer) -> Result<Running, String> {
        let channels = self.info().channels;
        match self {
            Output::Null { info, .. } => {
                let stop = Arc::new(AtomicBool::new(false));
                let rate = info.sample_rate.max(1) as f64;
                let stop2 = stop.clone();
                let handle = std::thread::Builder::new()
                    .name("masscap-null-out".into())
                    .spawn(move || {
                        const BLOCK: usize = 512;
                        let mut out = vec![0i32; channels.max(1) * BLOCK];
                        let period = Duration::from_secs_f64(BLOCK as f64 / rate);
                        let mut next = Instant::now();
                        while !stop2.load(Ordering::Acquire) {
                            renderer.render(BLOCK, channels, &mut out);
                            next += period;
                            let now = Instant::now();
                            if next > now {
                                std::thread::sleep(next - now);
                            } else {
                                next = now;
                            }
                        }
                    })
                    .map_err(|e| e.to_string())?;
                Ok(Running::Null { stop, handle: Some(handle) })
            }
            Output::Cpal { device, info, format } => {
                let config = StreamConfig { channels: channels as u16, sample_rate: info.sample_rate, buffer_size: cpal::BufferSize::Default };
                let fmt = *format;
                let mut planar: Vec<i32> = vec![0; channels * 4096];
                let data_cb = move |data: &mut Data, _: &cpal::OutputCallbackInfo| {
                    let frames = data.len() / channels;
                    if planar.len() < channels * frames {
                        planar.resize(channels * frames, 0);
                    }
                    renderer.render(frames, channels, &mut planar);
                    interleave(&planar, fmt, channels, frames, data);
                };
                let err_cb = |e: cpal::Error| log::error!("output stream error: {e}");
                let stream = device.build_output_stream_raw(config, fmt, data_cb, err_cb, None).map_err(|e| e.to_string())?;
                stream.play().map_err(|e| e.to_string())?;
                Ok(Running::Cpal(stream))
            }
        }
    }
}

/// Planar 24-bit-in-i32 → interleaved driver samples (the inverse of the recorder's `deinterleave`).
fn interleave(planar: &[i32], fmt: SampleFormat, channels: usize, frames: usize, data: &mut Data) {
    match fmt {
        SampleFormat::I32 => {
            let d = data.as_slice_mut::<i32>().unwrap();
            for f in 0..frames {
                for c in 0..channels {
                    d[f * channels + c] = planar[c * frames + f] << 8;
                }
            }
        }
        SampleFormat::I24 => {
            let d = data.as_slice_mut::<cpal::I24>().unwrap();
            for f in 0..frames {
                for c in 0..channels {
                    d[f * channels + c] = cpal::I24::new_unchecked(planar[c * frames + f]);
                }
            }
        }
        SampleFormat::I16 => {
            let d = data.as_slice_mut::<i16>().unwrap();
            for f in 0..frames {
                for c in 0..channels {
                    d[f * channels + c] = (planar[c * frames + f] >> 8) as i16;
                }
            }
        }
        SampleFormat::F32 => {
            let d = data.as_slice_mut::<f32>().unwrap();
            for f in 0..frames {
                for c in 0..channels {
                    d[f * channels + c] = planar[c * frames + f] as f32 / 8_388_608.0;
                }
            }
        }
        _ => {}
    }
}

/// Output device names for `--list-devices`.
pub fn list(kind: HostKind) -> Vec<String> {
    masscap_engine::input::cpal_input::list_output_devices(kind)
}
