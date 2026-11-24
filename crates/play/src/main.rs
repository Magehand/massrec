//! `masscap-play`: the playback console.
//!
//! `masscap-play [--take path] [--root dir]… [--config masscap.toml] [--device NAME] [--asio] [--null]
//!               [--offset N] [--buffer SECONDS] [--bind ADDR] [--list-devices]`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use masscap_engine::config::Config;
use masscap_engine::input::cpal_input::HostKind;
use masscap_play::app::{App, Settings};
use masscap_play::output::{self, OutputChoice};
use masscap_play::player::Buffering;

const DEFAULT_BIND: &str = "0.0.0.0:8081";

fn usage() -> &'static str {
    "masscap-play [--take path/to/take.json] [--root DIR]... [--config masscap.toml] [--device NAME] [--asio] [--null]\n\
     \x20            [--offset N] [--buffer SECONDS] [--bind ADDR (default 0.0.0.0:8081)] [--list-devices]\n\
     \n\
     --root      folder to search for takes (repeatable); default: the destinations in masscap.toml\n\
     --device    output device; default: the system default output\n\
     --asio      use the ASIO host (Windows builds with the asio feature)\n\
     --null      no audio device: play in real time into nothing (testing)\n\
     --offset    track N plays on output N + offset (default 0)\n\
     --buffer    read-ahead per track in seconds (default 2)"
}

struct Args {
    take: Option<PathBuf>,
    roots: Vec<PathBuf>,
    config: PathBuf,
    device: String,
    asio: bool,
    null: bool,
    offset: usize,
    buffer: Option<f64>,
    bind: SocketAddr,
    list: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        take: None,
        roots: vec![],
        config: default_config_path(),
        device: String::new(),
        asio: false,
        null: false,
        offset: 0,
        buffer: None,
        bind: DEFAULT_BIND.parse().expect("valid default bind address"),
        list: false,
    };
    let mut it = std::env::args().skip(1);
    let need = |it: &mut dyn Iterator<Item = String>, flag: &str| {
        it.next().unwrap_or_else(|| {
            eprintln!("{flag} needs a value\n{}", usage());
            std::process::exit(2)
        })
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--take" => a.take = Some(PathBuf::from(need(&mut it, "--take"))),
            "--root" => a.roots.push(PathBuf::from(need(&mut it, "--root"))),
            "--config" => a.config = PathBuf::from(need(&mut it, "--config")),
            "--device" => a.device = need(&mut it, "--device"),
            "--asio" => a.asio = true,
            "--null" => a.null = true,
            "--offset" => a.offset = need(&mut it, "--offset").parse().unwrap_or_else(|_| bad("--offset takes a number")),
            "--buffer" => a.buffer = Some(need(&mut it, "--buffer").parse().unwrap_or_else(|_| bad("--buffer takes seconds"))),
            "--bind" => a.bind = need(&mut it, "--bind").parse().unwrap_or_else(|_| bad("--bind needs an address like 0.0.0.0:8081")),
            "--list-devices" => a.list = true,
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => eprintln!("ignoring unknown argument {other}"),
        }
    }
    a
}

fn bad<T>(msg: &str) -> T {
    eprintln!("{msg}\n{}", usage());
    std::process::exit(2)
}

/// `masscap.toml` next to the executable, falling back to the working directory (as the recorder does).
fn default_config_path() -> PathBuf {
    let beside = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("masscap.toml")));
    match beside {
        Some(p) if p.exists() => p,
        _ => PathBuf::from("masscap.toml"),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = parse_args();
    let kind = if args.asio { HostKind::Asio } else { HostKind::System };
    if args.list {
        for n in output::list(kind) {
            println!("{n}");
        }
        return Ok(());
    }

    let mut roots = args.roots.clone();
    if roots.is_empty() && args.config.exists() {
        match Config::load(&args.config) {
            Ok(c) => roots = c.destinations.iter().map(|d| d.path.clone()).collect(),
            Err(e) => log::warn!("cannot read {}: {e}", args.config.display()),
        }
    }
    if roots.is_empty() {
        log::info!("no take folders configured (--root or masscap.toml); open takes by path in the console");
    }

    let mut buffering = Buffering::default();
    if let Some(s) = args.buffer {
        let s = s.clamp(0.5, 30.0);
        buffering = Buffering { ring_seconds: s * 1.5, ahead_seconds: s, prefill_seconds: (s / 4.0).min(0.5) };
    }
    let out = if args.null { OutputChoice::Null { sample_rate: None, channels: 0 } } else { OutputChoice::Device { kind, name: args.device.clone() } };
    let app = Arc::new(App::new(Settings { output: out, offset: args.offset, buffering, roots }));

    if let Some(t) = args.take.clone() {
        let a = app.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || a.open(&t)).await? {
            log::error!("cannot open take: {e}");
        }
    }

    let listener = tokio::net::TcpListener::bind(args.bind).await.with_context(|| format!("cannot listen on {}", args.bind))?;
    let port = args.bind.port();
    if args.bind.ip().is_unspecified() {
        log::info!("playback console at http://localhost:{port}/ (also reachable from the LAN)");
    } else {
        log::info!("playback console at http://{}/", args.bind);
    }
    tokio::spawn(shutdown_on_ctrl_c(app.clone()));
    axum::serve(listener, masscap_play::api::router(app)).await.context("web server failed")?;
    Ok(())
}

async fn shutdown_on_ctrl_c(app: Arc<App>) {
    if tokio::signal::ctrl_c().await.is_err() {
        return;
    }
    log::info!("shutting down");
    let _ = tokio::task::spawn_blocking(move || app.shutdown()).await;
    std::process::exit(0);
}
