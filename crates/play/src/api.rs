//! HTTP routes: the page, its assets, the status stream, transport and waveform peaks.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_stream::wrappers::IntervalStream;
use tokio_stream::{Stream, StreamExt};

use crate::app::{App, Opened};

type St = State<Arc<App>>;

const STREAM_INTERVAL: Duration = Duration::from_millis(100);

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8") }))
        .route("/static/{file}", get(static_file))
        .route("/api/status", get(status_once))
        .route("/api/status/stream", get(status_stream))
        .route("/api/takes", get(takes))
        .route("/api/open", post(open))
        .route("/api/close", post(close))
        .route("/api/play", post(play))
        .route("/api/pause", post(pause))
        .route("/api/seek", post(seek))
        .route("/api/select", post(select))
        .route("/api/mute", post(mute))
        .route("/api/peaks", get(peaks))
        .with_state(app)
}

// ---- pages and assets ------------------------------------------------------------

const INDEX_HTML: &str = include_str!("../static/index.html");

fn asset(body: &'static str, ctype: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ctype), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

async fn static_file(Path(file): Path<String>) -> Response {
    match file.as_str() {
        // The recorder console's look, shared rather than copied.
        "common.css" => asset(include_str!("../../web/static/common.css"), "text/css; charset=utf-8"),
        "play.css" => asset(include_str!("../static/play.css"), "text/css; charset=utf-8"),
        "play.js" => asset(include_str!("../static/play.js"), "text/javascript; charset=utf-8"),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---- status ------------------------------------------------------------------------

/// Status, plus the take info whenever it changed since this stream last sent it.
fn payload(app: &App, sent_version: &mut u64) -> Value {
    let mut v = app.status();
    let ver = app.info_version.load(Ordering::Relaxed);
    if ver != *sent_version {
        v["info"] = app.info();
        *sent_version = ver;
    }
    v
}

async fn status_once(State(a): St) -> Json<Value> {
    Json(payload(&a, &mut 0))
}

async fn status_stream(State(a): St) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let mut tick = tokio::time::interval(STREAM_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sent = 0u64;
    let stream = IntervalStream::new(tick).map(move |_| Ok(SseEvent::default().data(payload(&a, &mut sent).to_string())));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---- actions ------------------------------------------------------------------------

fn reply(r: Result<(), String>) -> Response {
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(m) => (StatusCode::CONFLICT, m).into_response(),
    }
}

fn parse<T: DeserializeOwned + Default>(b: &Bytes) -> Result<T, Response> {
    if b.iter().all(|c| c.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(b).map_err(|e| (StatusCode::BAD_REQUEST, format!("bad JSON body: {e}")).into_response())
}

/// Run blocking work (file opens, seeks that wait for the disks) off the async workers.
async fn blocking(f: impl FnOnce() -> Result<(), String> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => reply(r),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn takes(State(a): St) -> Response {
    match tokio::task::spawn_blocking(move || a.takes()).await {
        Ok(v) => Json(json!(v)).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct OpenBody {
    #[serde(default)]
    path: String,
}

async fn open(State(a): St, b: Bytes) -> Response {
    let body: OpenBody = match parse(&b) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if body.path.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "path is required").into_response();
    }
    let path = PathBuf::from(body.path.trim());
    match tokio::task::spawn_blocking(move || a.open(&path)).await {
        Ok(Ok(Opened::Take)) => Json(json!({ "opened": true })).into_response(),
        Ok(Ok(Opened::Folder(n))) => Json(json!({ "opened": false, "takes": n })).into_response(),
        Ok(Err(m)) => (StatusCode::CONFLICT, m).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn close(State(a): St) -> Response {
    blocking(move || {
        a.close();
        Ok(())
    })
    .await
}

async fn play(State(a): St) -> Response {
    blocking(move || {
        let p = a.player().ok_or("no take open")?;
        p.play();
        Ok(())
    })
    .await
}

async fn pause(State(a): St) -> Response {
    let Some(p) = a.player() else { return reply(Err("no take open".into())) };
    p.pause();
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize, Default)]
struct SeekBody {
    #[serde(default)]
    frame: u64,
    /// Keep playing after the seek; default: whatever it was doing.
    #[serde(default)]
    play: Option<bool>,
}

async fn seek(State(a): St, b: Bytes) -> Response {
    let body: SeekBody = match parse(&b) {
        Ok(v) => v,
        Err(r) => return r,
    };
    blocking(move || {
        let p = a.player().ok_or("no take open")?;
        let play = body.play.unwrap_or_else(|| p.is_playing());
        p.seek(body.frame, play)
    })
    .await
}

#[derive(Deserialize, Default)]
struct TrackBody {
    /// 0-based track index.
    #[serde(default)]
    track: usize,
    #[serde(default)]
    on: bool,
}

async fn select(State(a): St, b: Bytes) -> Response {
    match parse::<TrackBody>(&b) {
        Ok(t) => reply(a.select(t.track)),
        Err(r) => r,
    }
}

async fn mute(State(a): St, b: Bytes) -> Response {
    let t: TrackBody = match parse(&b) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(p) = a.player() else { return reply(Err("no take open".into())) };
    if p.set_muted(t.track, t.on) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::BAD_REQUEST, "no such track").into_response()
    }
}

#[derive(Deserialize)]
struct PeaksQuery {
    track: usize,
    from: u64,
    to: u64,
    px: usize,
}

/// `{ track, from, to, progress, peaks: [min, max, min, max, …] }`, 16-bit full scale.
async fn peaks(State(a): St, Query(q): Query<PeaksQuery>) -> Response {
    let Some(p) = a.peaks_for(q.track) else { return (StatusCode::NOT_FOUND, "no such track").into_response() };
    let cols = p.columns(q.from, q.to, q.px);
    let flat: Vec<i16> = cols.iter().flat_map(|c| [c[0], c[1]]).collect();
    let error = p.error.read().clone();
    Json(json!({ "track": q.track, "from": q.from, "to": q.to, "progress": p.progress(), "error": error, "peaks": flat })).into_response()
}
