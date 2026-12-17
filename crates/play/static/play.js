// MASSCAP playback console: status stream, transport, waveform with seek and zoom, track grid.
"use strict";

(() => {
  const $ = (id) => document.getElementById(id);
  const pad = (n) => String(n).padStart(2, "0");
  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);

  let info = { open: false };
  let status = null;
  let statusAt = 0; // performance.now() when `status` arrived
  let view = { from: 0, to: 1 }; // frames shown in the waveform
  let peaks = null; // { track, from, to, px, data: Int16Array-like, progress }
  let peaksTimer = 0;
  let peaksInflight = false;
  let dragFrame = null; // frame under the pointer while dragging
  let trackEls = [];

  // ---- formatting ------------------------------------------------------------
  function clock(sec) {
    const s = Math.max(0, sec || 0);
    const w = Math.floor(s);
    return `${pad(Math.floor(w / 3600))}:${pad(Math.floor(w / 60) % 60)}:${pad(w % 60)}.${Math.floor((s - w) * 10)}`;
  }
  function short(sec) {
    const w = Math.max(0, Math.round(sec));
    const h = Math.floor(w / 3600);
    return h ? `${h}:${pad(Math.floor(w / 60) % 60)}:${pad(w % 60)}` : `${pad(Math.floor(w / 60))}:${pad(w % 60)}`;
  }
  const rate = () => info.sample_rate || 48000;
  const ch3 = (n) => String(n).padStart(3, "0");
  function rateHuman(bps) {
    if (bps >= 1e6) return (bps / 1e6).toFixed(1) + " MB/s";
    if (bps >= 1e3) return (bps / 1e3).toFixed(0) + " kB/s";
    return "0 MB/s";
  }

  function setText(id, t) {
    const el = $(id);
    if (el && el.textContent !== t) el.textContent = t;
  }

  let toastTimer = 0;
  function toast(msg, err) {
    const t = $("toast");
    t.textContent = msg;
    t.className = "toast" + (err ? " err" : "");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => t.classList.add("hidden"), 4000);
  }

  // ---- API -------------------------------------------------------------------
  async function post(path, body) {
    try {
      const r = await fetch(path, { method: "POST", headers: { "Content-Type": "application/json" }, body: body ? JSON.stringify(body) : "" });
      if (!r.ok) toast(await r.text() || r.statusText, true);
      return r.ok;
    } catch (e) {
      toast(String(e), true);
      return false;
    }
  }

  async function loadTakes() {
    try {
      const list = await (await fetch("/api/takes")).json();
      const sel = $("takes");
      const cur = info.open ? info.path : "";
      sel.innerHTML = list.length
        ? `<option value="">Choose a take…</option>` +
          list.map((t) => {
            const len = t.seconds != null ? " · " + short(t.seconds) : "";
            return `<option value="${esc(t.path)}"${t.path === cur ? " selected" : ""}>${esc(t.session)} / ${esc(t.take)} · ${t.channels} ch${len}</option>`;
          }).join("")
        : `<option value="">No takes found</option>`;
    } catch (_) {
      /* stream reconnect will retry */
    }
  }

  async function openTake(path) {
    if (!path) return;
    setText("wave-state", "opening…");
    try {
      const r = await fetch("/api/open", { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ path }) });
      if (!r.ok) {
        toast((await r.text()) || r.statusText, true);
        return;
      }
      $("take-path").value = "";
      const res = await r.json().catch(() => ({}));
      await loadTakes();
      if (res.opened === false) {
        // A folder of takes: it is searched from now on; let the operator pick one.
        toast(`Found ${res.takes} takes in ${path}`);
        $("takes").focus();
      }
    } catch (e) {
      toast(String(e), true);
    }
  }

  // ---- status stream ---------------------------------------------------------------
  function connect() {
    const es = new EventSource("/api/status/stream");
    es.onopen = () => {
      $("conn").textContent = "● connected";
      $("conn").classList.remove("down");
      loadTakes();
    };
    es.onerror = () => {
      $("conn").textContent = "● reconnecting…";
      $("conn").classList.add("down");
    };
    es.onmessage = (ev) => {
      const s = JSON.parse(ev.data);
      if (s.info) applyInfo(s.info);
      applyStatus(s);
    };
  }

  function applyInfo(i) {
    info = i;
    $("empty").classList.toggle("hidden", i.open);
    $("loaded").classList.toggle("hidden", !i.open);
    if (!i.open) {
      setText("output", "");
      setText("roots", i.roots && i.roots.length ? "Searching: " + i.roots.join(", ") : "No take folders configured (start with --root DIR).");
      peaks = null;
      return;
    }
    const o = i.output;
    setText("output", o ? `Out: ${o.name} · ${o.channels} ch · ${o.sample_rate / 1000} kHz` : "");
    setText("total", "/ " + clock(i.frames / rate()));
    setText("st-route", i.offset ? `ch N → out N+${i.offset}` : "ch N → out N");
    const rateEl = $("st-rate");
    rateEl.textContent = o ? `${i.sample_rate / 1000} kHz = ${o.sample_rate / 1000} kHz` : `${i.sample_rate / 1000} kHz`;
    rateEl.className = "value ok";
    const missing = i.tracks.filter((t) => t.problem).length;
    setText("tracks-sum", `${i.tracks.length} files on ${i.disks} disk${i.disks === 1 ? "" : "s"}` + (missing ? ` · ${missing} unreadable (silent)` : ""));
    buildTracks();
    view = { from: 0, to: Math.max(1, i.frames) };
    peaks = null;
    document.title = `${i.title} · MASSCAP Playback`;
    loadTakes();
  }

  function applyStatus(s) {
    status = s;
    statusAt = performance.now();
    $("errbar").classList.toggle("hidden", !s.error);
    if (s.error) setText("errmsg", s.error);
    if (!s.open || !info.open) return;

    const playing = s.state === "Playing";
    const pill = $("pill");
    const label = { Playing: "Playing", Paused: s.position >= s.frames ? "End of take" : "Paused", Seeking: "Seeking" }[s.state] || s.state;
    setText("pill", label);
    pill.className = "pill " + (s.state === "Seeking" ? "warn" : "ok");
    $("toggle").classList.toggle("playing", playing);
    $("ico-play").classList.toggle("hidden", playing);
    $("ico-pause").classList.toggle("hidden", !playing);
    setText("toggle-label", playing ? "PAUSE" : "PLAY");
    $("toggle").setAttribute("aria-label", playing ? "Pause" : "Play");

    setText("st-read", rateHuman(s.read_bps));
    setText("st-ahead", s.buffered_seconds.toFixed(1) + " s");
    const under = $("st-under");
    setText("st-under", String(s.underruns));
    under.className = "value" + (s.underruns ? " bad" : "");

    const t = info.tracks[s.selected];
    if (t) {
      setText("wave-title", `ch${ch3(t.channel)} ${t.name}`);
      setText("wave-path", t.path);
      $("wave-path").title = t.path;
    }
    const waveState = s.peaks_progress < 1 ? `building waveform ${Math.floor(s.peaks_progress * 100)}%` : "";
    setText("wave-state", waveState);
    if (!peaksTimer && !peaksInflight && (!peaks || peaks.track !== s.selected || peaks.progress < 1)) schedulePeaks(peaks && peaks.track === s.selected ? 300 : 0);

    for (let k = 0; k < trackEls.length; k++) {
      const el = trackEls[k];
      const m = s.meters[k];
      const hold = m ? m[1] : -144;
      const pct = Math.max(0, Math.min(100, ((hold + 60) / 60) * 100));
      el.bar.style.width = pct.toFixed(0) + "%";
      el.bar.classList.toggle("hot", hold > -3);
      const muted = !!s.muted[k];
      if (el.muted !== muted) {
        el.muted = muted;
        el.root.classList.toggle("muted", muted);
        el.mute.setAttribute("aria-pressed", String(muted));
      }
      const sel = k === s.selected;
      if (el.sel !== sel) {
        el.sel = sel;
        el.root.classList.toggle("sel", sel);
        el.main.setAttribute("aria-pressed", String(sel));
      }
    }
  }

  // Interpolated playhead between 10 Hz status updates.
  function playhead() {
    if (!status || !status.open) return 0;
    let p = status.position;
    if (status.state === "Playing") p += ((performance.now() - statusAt) / 1000) * rate();
    return Math.min(p, status.frames);
  }

  // ---- tracks -----------------------------------------------------------------
  function buildTracks() {
    const outs = info.output ? info.output.channels : 0;
    const box = $("tracks");
    box.innerHTML = info.tracks
      .map((t, k) => {
        const o = k + info.offset + 1;
        const out = o <= outs ? `out ${o}` : "—";
        const title = t.problem ? `${t.path}: ${t.problem}` : t.path;
        return `<div class="trk${t.problem ? " bad" : ""}" data-k="${k}">
          <button class="main" aria-pressed="false" title="${esc(title)}"><span class="num">${ch3(t.channel)}</span><span class="name">${esc(t.name)}${t.problem ? " (silent)" : ""}</span><span class="meter" aria-hidden="true"><i></i></span><span class="out">${out}</span></button>
          <button class="mute" aria-pressed="false" aria-label="Mute ch${ch3(t.channel)}" title="Mute">M</button>
        </div>`;
      })
      .join("");
    trackEls = [...box.children].map((root) => ({ root, main: root.querySelector(".main"), mute: root.querySelector(".mute"), bar: root.querySelector(".meter i"), muted: false, sel: false }));
  }

  $("tracks").addEventListener("click", (e) => {
    const row = e.target.closest(".trk");
    if (!row) return;
    const k = Number(row.dataset.k);
    if (e.target.closest(".mute")) {
      post("/api/mute", { track: k, on: !(status && status.muted[k]) });
    } else if (e.target.closest(".main")) {
      peaks = null;
      post("/api/select", { track: k });
    }
  });
  $("unmute-all").onclick = () => {
    if (!status) return;
    status.muted.forEach((m, k) => m && post("/api/mute", { track: k, on: false }));
  };

  // ---- waveform ------------------------------------------------------------------
  const canvas = $("wave");
  const ctx = canvas.getContext("2d");
  const RULER = 20;
  const css = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();

  function schedulePeaks(delay) {
    clearTimeout(peaksTimer);
    peaksTimer = setTimeout(fetchPeaks, delay);
  }

  async function fetchPeaks() {
    peaksTimer = 0;
    if (!info.open || !status) return;
    if (peaksInflight) {
      schedulePeaks(50);
      return;
    }
    peaksInflight = true;
    try {
      await fetchPeaksNow();
    } finally {
      peaksInflight = false;
    }
  }

  async function fetchPeaksNow() {
    const track = status.selected;
    const px = Math.max(1, Math.floor(canvas.clientWidth * (window.devicePixelRatio || 1)));
    const from = Math.floor(view.from), to = Math.ceil(view.to);
    try {
      const r = await fetch(`/api/peaks?track=${track}&from=${from}&to=${to}&px=${px}`);
      if (!r.ok) return;
      const j = await r.json();
      if (!status || j.track !== status.selected) return;
      peaks = { track: j.track, from: j.from, to: j.to, px, data: j.peaks, progress: j.progress };
      if (j.error) toast(`waveform: ${j.error}`, true);
      if (j.progress < 1) schedulePeaks(400);
    } catch (_) {
      schedulePeaks(1000);
    }
  }

  const frameToX = (f, w) => ((f - view.from) / (view.to - view.from)) * w;
  const xToFrame = (x, w) => Math.round(view.from + (x / w) * (view.to - view.from));

  function draw() {
    requestAnimationFrame(draw);
    if (!info.open) return;
    const dpr = window.devicePixelRatio || 1;
    const W = Math.floor(canvas.clientWidth * dpr), H = Math.floor(canvas.clientHeight * dpr);
    if (canvas.width !== W || canvas.height !== H) {
      canvas.width = W;
      canvas.height = H;
      schedulePeaks(80);
    }
    const ruler = RULER * dpr;
    const waveH = H - ruler;
    const mid = waveH / 2;
    ctx.clearRect(0, 0, W, H);

    const head = playhead();
    const headX = frameToX(head, W);
    // Peaks: played part green, the rest grey. Stale peaks (other zoom) are stretched until new ones arrive.
    if (peaks && peaks.data.length) {
      const n = peaks.data.length / 2;
      const scale = (mid - 2 * dpr) / 32768;
      const played = css("--green") || "#4a9d5f";
      const rest = "#4a525c";
      for (let c = 0; c < n; c++) {
        const f0 = peaks.from + ((peaks.to - peaks.from) * c) / n;
        const f1 = peaks.from + ((peaks.to - peaks.from) * (c + 1)) / n;
        const x0 = frameToX(f0, W), x1 = frameToX(f1, W);
        if (x1 < 0 || x0 > W) continue;
        const lo = peaks.data[2 * c], hi = peaks.data[2 * c + 1];
        const top = mid - Math.max(hi, 0) * scale;
        const bot = mid - Math.min(lo, 0) * scale;
        ctx.fillStyle = f0 < head ? played : rest;
        ctx.fillRect(x0, Math.min(top, mid - 0.5 * dpr), Math.max(1, x1 - x0), Math.max(1 * dpr, bot - top));
      }
    }
    // Centre line.
    ctx.fillStyle = "#1c2027";
    ctx.fillRect(0, mid, W, 1);

    // Ruler.
    ctx.fillStyle = css("--panel") || "#0e1013";
    ctx.fillRect(0, waveH, W, ruler);
    ctx.fillStyle = "#8d949c";
    ctx.font = `${11 * dpr}px ui-monospace, Menlo, Consolas, monospace`;
    ctx.textBaseline = "middle";
    const span = (view.to - view.from) / rate();
    const steps = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600];
    const step = steps.find((s) => (s / span) * W >= 90 * dpr) || 7200;
    for (let t = Math.ceil(view.from / rate() / step) * step; t * rate() <= view.to; t += step) {
      const x = frameToX(t * rate(), W);
      ctx.fillRect(x, waveH, 1, 5 * dpr);
      const label = short(t);
      if (x + 4 * dpr + ctx.measureText(label).width <= W) ctx.fillText(label, x + 4 * dpr, waveH + ruler / 2);
    }

    // Markers.
    ctx.textBaseline = "top";
    for (const m of info.markers) {
      const x = frameToX(m.frame, W);
      if (x < -2 || x > W + 2) continue;
      ctx.fillStyle = "rgba(216, 196, 106, .55)";
      ctx.fillRect(x, 0, 1 * dpr, waveH);
      const label = `${m.index}${m.label ? " " + m.label : ""}`;
      const tw = ctx.measureText(label).width + 8 * dpr;
      ctx.fillStyle = "#221c10";
      ctx.fillRect(x, 2 * dpr, tw, 16 * dpr);
      ctx.fillStyle = "#d8c46a";
      ctx.fillText(label, x + 4 * dpr, 4 * dpr);
    }

    // Drag ghost and playhead.
    if (dragFrame != null) {
      ctx.fillStyle = "rgba(232, 234, 236, .45)";
      ctx.fillRect(frameToX(dragFrame, W), 0, 1 * dpr, waveH);
    }
    if (headX >= -2 && headX <= W + 2) {
      ctx.fillStyle = "#e8eaec";
      ctx.fillRect(headX - dpr, 0, 2 * dpr, waveH);
    }
    setText("clock", clock(head / rate()));
  }

  function canvasX(e) {
    const r = canvas.getBoundingClientRect();
    return (e.clientX - r.left) * (canvas.width / r.width);
  }
  canvas.addEventListener("pointerdown", (e) => {
    if (!info.open || e.button !== 0) return;
    canvas.setPointerCapture(e.pointerId);
    dragFrame = xToFrame(canvasX(e), canvas.width);
  });
  canvas.addEventListener("pointermove", (e) => {
    if (dragFrame == null) return;
    dragFrame = Math.max(0, Math.min(info.frames, xToFrame(canvasX(e), canvas.width)));
  });
  canvas.addEventListener("pointerup", () => {
    if (dragFrame == null) return;
    const f = Math.max(0, Math.min(info.frames, dragFrame));
    dragFrame = null;
    seek(f);
  });
  canvas.addEventListener("pointercancel", () => (dragFrame = null));
  canvas.addEventListener("dblclick", () => zoomReset());
  canvas.addEventListener(
    "wheel",
    (e) => {
      if (!info.open) return;
      e.preventDefault();
      const W = canvas.width;
      const at = xToFrame(canvasX(e), W);
      const span = view.to - view.from;
      const minSpan = Math.max(rate() * 0.05, W * 256);
      let ns = Math.min(info.frames, Math.max(minSpan, span * Math.pow(1.0015, e.deltaY)));
      if (Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        // Horizontal scroll pans.
        ns = span;
        const shift = (e.deltaX / W) * span * 2;
        view = clampView(view.from + shift, view.from + shift + ns);
      } else {
        const frac = (at - view.from) / span;
        view = clampView(at - frac * ns, at - frac * ns + ns);
      }
      schedulePeaks(60);
    },
    { passive: false },
  );
  function clampView(from, to) {
    const span = to - from;
    if (from < 0) return { from: 0, to: span };
    if (to > info.frames) return { from: Math.max(0, info.frames - span), to: info.frames };
    return { from, to };
  }
  function zoomReset() {
    view = { from: 0, to: Math.max(1, info.frames) };
    schedulePeaks(0);
  }
  $("zoom-reset").onclick = zoomReset;

  // ---- transport ---------------------------------------------------------------------
  function seek(frame) {
    frame = Math.max(0, Math.min(info.frames, Math.round(frame)));
    // Keep the playhead in view when zoomed.
    if (frame < view.from || frame > view.to) {
      const span = view.to - view.from;
      view = clampView(frame - span / 4, frame - span / 4 + span);
      schedulePeaks(0);
    }
    if (status) {
      status.position = frame;
      statusAt = performance.now();
    }
    post("/api/seek", { frame });
  }
  const toggle = () => status && post(status.state === "Playing" ? "/api/pause" : "/api/play");
  const nudge = (sec) => status && seek(playhead() + sec * rate());
  function nextMarker() {
    const p = playhead() + rate() * 0.25;
    const m = (info.markers || []).find((x) => x.frame > p);
    if (m) seek(m.frame);
    else toast("No later marker");
  }
  $("toggle").onclick = toggle;
  $("back").onclick = () => nudge(-10);
  $("fwd").onclick = () => nudge(10);
  $("next-marker").onclick = nextMarker;
  $("open").onclick = () => openTake($("take-path").value.trim() || $("takes").value);
  $("takes").onchange = () => openTake($("takes").value);
  $("take-path").addEventListener("keydown", (e) => {
    if (e.key === "Enter") openTake($("take-path").value.trim());
  });

  // Space is play/pause everywhere: stop it from also "clicking" a focused button.
  document.addEventListener("keyup", (e) => {
    if (e.key === " " && info.open && (e.target.tagName || "").toLowerCase() === "button") e.preventDefault();
  });
  document.addEventListener("keydown", (e) => {
    if (!info.open || e.ctrlKey || e.metaKey || e.altKey) return;
    const tag = (e.target.tagName || "").toLowerCase();
    if (tag === "input" || tag === "select" || tag === "textarea") return;
    if (e.key === " ") {
      e.preventDefault();
      toggle();
    } else if (e.key === "ArrowLeft") {
      e.preventDefault();
      nudge(e.shiftKey ? -1 : -10);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      nudge(e.shiftKey ? 1 : 10);
    } else if (e.key === "m" || e.key === "M") {
      nextMarker();
    } else if (e.key === "Home") {
      seek(0);
    }
  });

  connect();
  requestAnimationFrame(draw);
})();
