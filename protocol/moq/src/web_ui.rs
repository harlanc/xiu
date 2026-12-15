//! Built-in zero-dependency WebTransport (`h3`, `WT-Protocol: moqt-22`) + WebCodecs
//! low-latency player (`GET /{app}/{stream}`) and camera/screen publisher (`GET /{app}/{stream}/publish`).

use axum::{
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use xiu_core::media::StreamKey;

use crate::path::strip_msf_suffix;

/// Shared immutable state served by the same-port TCP HTTP helper (`web_ui = true`).
#[derive(Clone, Debug)]
pub struct WebUiState {
    pub fingerprint_hex: std::sync::Arc<str>,
    pub quic_port: u16,
    pub is_self_signed: bool,
}

/// Shared `moqt-22` + `MSF draft-01` + `LOC draft-04` JavaScript wire codec embedded in both pages.
const MOQT22_WIRE_JS: &str = r#"
const TE = new TextEncoder();
const TD = new TextDecoder();

function hexToBytes(hex) {
  const s = hex.trim();
  if (s.length !== 64) throw new Error("invalid SHA-256 fingerprint length: " + s.length);
  const out = new Uint8Array(32);
  for (let i = 0; i < 32; i++) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return out;
}

function b64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function bytesToB64(u8) {
  let s = "";
  for (let i = 0; i < u8.length; i++) s += String.fromCharCode(u8[i]);
  return btoa(s);
}

function concatBytes(...arrays) {
  let total = 0;
  for (const a of arrays) total += a.length;
  const out = new Uint8Array(total);
  let off = 0;
  for (const a of arrays) { out.set(a, off); off += a.length; }
  return out;
}

function encodeVarint(v) {
  const n = BigInt(v);
  if (n < 0n) throw new RangeError("negative QUIC varint");
  if (n < 64n) return new Uint8Array([Number(n)]);
  if (n < 16384n) return new Uint8Array([0x40 | Number(n >> 8n), Number(n & 0xffn)]);
  if (n < 1073741824n) {
    return new Uint8Array([
      0x80 | Number((n >> 24n) & 0x3fn),
      Number((n >> 16n) & 0xffn),
      Number((n >> 8n) & 0xffn),
      Number(n & 0xffn),
    ]);
  }
  return new Uint8Array([
    0xc0 | Number((n >> 56n) & 0x3fn),
    Number((n >> 48n) & 0xffn),
    Number((n >> 40n) & 0xffn),
    Number((n >> 32n) & 0xffn),
    Number((n >> 24n) & 0xffn),
    Number((n >> 16n) & 0xffn),
    Number((n >> 8n) & 0xffn),
    Number(n & 0xffn),
  ]);
}

function encodeStr(str) {
  const b = TE.encode(str);
  return concatBytes(encodeVarint(b.length), b);
}

function encodeNamespace(segs) {
  const parts = [encodeVarint(segs.length)];
  for (const s of segs) parts.push(encodeStr(s));
  return concatBytes(...parts);
}

// moqt-22 control & request message framing MUST use u16 Big-Endian length!
function encodeFrame(msgType, body) {
  if (body.length > 65535) throw new RangeError("moqt-22 message exceeds 65535 bytes");
  const t = encodeVarint(msgType);
  const len = new Uint8Array([(body.length >> 8) & 0xff, body.length & 0xff]);
  return concatBytes(t, len, body);
}

function encodeSetup() {
  const impl = TE.encode("xiu-web");
  const body = concatBytes(encodeVarint(0x07), encodeVarint(impl.length), impl);
  return encodeFrame(0x2f00, body);
}

function encodeSubscribe(reqId, ns, trackName) {
  const params = new Uint8Array([
    0x03,       // num_params = 3
    0x10, 0x01, // 0x10 FORWARD = true
    0x10, 0x80, // +0x10 -> 0x20 SUBSCRIBER_PRIORITY = 128
    0x02, 0x02, // +0x02 -> 0x22 GROUP_ORDER = Descending
  ]);
  const body = concatBytes(encodeVarint(reqId), encodeNamespace(ns), encodeStr(trackName), params);
  return encodeFrame(0x03, body);
}

function encodeSubscribeOk(trackAlias) {
  return encodeFrame(0x04, concatBytes(encodeVarint(trackAlias), new Uint8Array([0x00])));
}

function encodePublishNamespace(reqId, ns) {
  return encodeFrame(0x06, concatBytes(encodeVarint(reqId), encodeNamespace(ns), new Uint8Array([0x00])));
}

function encodeGroupHeader(trackAlias, groupId, prio) {
  return concatBytes(
    encodeVarint(0x5c),
    encodeVarint(trackAlias),
    encodeVarint(groupId),
    new Uint8Array([0x00, prio & 0xff])
  );
}

function encodeLocObject(idDelta, ptsUs, codecBytes) {
  const ts = Math.max(0, Math.round(ptsUs));
  const props = concatBytes(encodeVarint(0x10), encodeVarint(ts));
  const loc = concatBytes(encodeVarint(props.length), props, codecBytes);
  return concatBytes(encodeVarint(idDelta), encodeVarint(loc.length), loc);
}

class BufCursor {
  constructor(u8) { this.u8 = u8; this.pos = 0; }
  rem() { return this.u8.length - this.pos; }
  readU8() {
    if (this.pos >= this.u8.length) throw new Error("EOF");
    return this.u8[this.pos++];
  }
  readVarint() {
    if (this.pos >= this.u8.length) throw new Error("EOF");
    const tag = this.u8[this.pos] >> 6;
    const len = 1 << tag;
    if (this.pos + len > this.u8.length) throw new Error("EOF");
    let v = BigInt(this.u8[this.pos] & 0x3f);
    for (let i = 1; i < len; i++) v = (v << 8n) | BigInt(this.u8[this.pos + i]);
    this.pos += len;
    return Number(v);
  }
  readBytes(n) {
    if (this.pos + n > this.u8.length) throw new Error("EOF");
    const s = this.u8.subarray(this.pos, this.pos + n);
    this.pos += n;
    return s;
  }
  readStr() { return TD.decode(this.readBytes(this.readVarint())); }
}

class StreamReader {
  constructor(readable) {
    this.reader = readable.getReader();
    this.buf = new Uint8Array(0);
    this.eof = false;
  }
  async ensure(n) {
    while (this.buf.length < n) {
      const { value, done } = await this.reader.read();
      if (done) { this.eof = true; return false; }
      if (value && value.length) this.buf = this.buf.length ? concatBytes(this.buf, value) : value;
    }
    return true;
  }
  consume(n) {
    const out = this.buf.subarray(0, n);
    this.buf = this.buf.subarray(n);
    return out;
  }
  async readU8() {
    if (!(await this.ensure(1))) return null;
    return this.consume(1)[0];
  }
  async readVarint() {
    if (!(await this.ensure(1))) return null;
    const len = 1 << (this.buf[0] >> 6);
    if (!(await this.ensure(len))) throw new Error("truncated varint");
    const b = this.consume(len);
    let v = BigInt(b[0] & 0x3f);
    for (let i = 1; i < len; i++) v = (v << 8n) | BigInt(b[i]);
    return Number(v);
  }
  async readExact(n) {
    if (n === 0) return new Uint8Array(0);
    if (!(await this.ensure(n))) throw new Error("truncated stream payload");
    return this.consume(n);
  }
  async readFrame() {
    const msgType = await this.readVarint();
    if (msgType === null) return null;
    const lenBytes = await this.readExact(2);
    const bodyLen = (lenBytes[0] << 8) | lenBytes[1];
    const body = await this.readExact(bodyLen);
    return { msgType, body };
  }
}

function decodeLocPayload(raw) {
  const c = new BufCursor(raw);
  const propsLen = c.readVarint();
  const pc = new BufCursor(c.readBytes(propsLen));
  let prevId = 0, idx = 0, ts = 0, timescale = 1000000;
  while (pc.rem() > 0) {
    const delta = pc.readVarint();
    const id = idx === 0 ? delta : prevId + delta;
    prevId = id; idx++;
    if ((id & 1) === 0) {
      const val = pc.readVarint();
      if (id === 0x10 || id === 0x06) ts = val;
      else if (id === 0x08 && val > 0) timescale = val;
    } else {
      pc.readBytes(pc.readVarint());
    }
  }
  const ptsUs = timescale === 1000000 ? ts : Math.round((ts * 1000000) / timescale);
  return { ptsUs, payload: raw.subarray(c.pos) };
}

async function openMoqTransport(wtUrl, selfSigned) {
  const opts = { protocols: ["moqt-22"] };
  if (selfSigned) {
    const res = await fetch("/certificate.sha256", { cache: "no-store" });
    if (!res.ok) throw new Error("GET /certificate.sha256 HTTP " + res.status);
    const hex = (await res.text()).trim();
    opts.serverCertificateHashes = [{ algorithm: "sha-256", value: hexToBytes(hex) }];
  }
  const wt = new WebTransport(wtUrl, opts);
  await wt.ready;
  // Open outgoing Control stream, send SETUP (0x2F00), and KEEP OPEN without closing!
  const ctrlStream = await wt.createUnidirectionalStream();
  const ctrlWriter = ctrlStream.getWriter();
  await ctrlWriter.write(encodeSetup());
  return { wt, ctrlWriter };
}
"#;

const SHARED_CSS: &str = r#"
:root { color-scheme: dark; --bg: #0b0f17; --card: #131a27; --border: #233047; --accent: #38bdf8; --ok: #22c55e; --err: #ef4444; --muted: #94a3b8; }
* { box-sizing: border-box; }
body { margin: 0; font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: var(--bg); color: #e2e8f0; padding: 20px; }
.wrap { max-width: 1040px; margin: 0 auto; display: grid; gap: 14px; }
.bar { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; justify-content: space-between; background: var(--card); border: 1px solid var(--border); border-radius: 10px; padding: 12px 16px; }
.title { font-weight: 650; font-size: 16px; display: flex; align-items: center; gap: 8px; }
.badge { font-size: 12px; padding: 2px 8px; border-radius: 999px; background: #1e293b; border: 1px solid var(--border); color: var(--accent); font-family: ui-monospace, monospace; }
.controls { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
button, select, input { background: #1e293b; color: #f8fafc; border: 1px solid var(--border); border-radius: 6px; padding: 7px 12px; font-size: 13px; }
input[type="file"] { max-width: 240px; padding: 5px 8px; }
input[type="checkbox"] { padding: 0; margin: 0; accent-color: var(--accent); }
label { display: inline-flex; align-items: center; gap: 5px; font-size: 13px; cursor: pointer; }
button { cursor: pointer; font-weight: 600; }
button.primary { background: #0284c7; border-color: #38bdf8; }
button.danger { background: #991b1b; border-color: #ef4444; }
button:disabled { opacity: 0.45; cursor: not-allowed; }
.stage { position: relative; background: #05070b; border: 1px solid var(--border); border-radius: 10px; overflow: hidden; aspect-ratio: 16 / 9; display: flex; align-items: center; justify-content: center; }
canvas, video { width: 100%; height: 100%; object-fit: contain; display: block; }
.stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 10px; }
.stat { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; }
.stat .k { font-size: 11px; text-transform: uppercase; letter-spacing: 0.04em; color: var(--muted); }
.stat .v { font-size: 15px; font-weight: 600; margin-top: 3px; font-family: ui-monospace, monospace; word-break: break-all; }
.log { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; font-family: ui-monospace, monospace; font-size: 12px; max-height: 150px; overflow-y: auto; color: #cbd5e1; white-space: pre-wrap; }
a { color: var(--accent); text-decoration: none; font-size: 13px; }
"#;

/// Axum handler for `GET /{app}/{stream}` (built-in MoQ WebTransport + WebCodecs player).
pub async fn handle_watch_page(
    State(state): State<WebUiState>,
    Path((app, stream)): Path<(String, String)>,
) -> Response {
    let (clean_stream, _) = strip_msf_suffix(&stream);
    if StreamKey::new(&app, clean_stream).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            "invalid stream path",
        )
            .into_response();
    }
    html_response(render_watch_html(
        &app,
        clean_stream,
        state.quic_port,
        state.is_self_signed,
    ))
}

/// Axum handler for `GET /{app}/{stream}/publish` (built-in MoQ WebTransport + WebCodecs publisher).
pub async fn handle_publish_page(
    State(state): State<WebUiState>,
    Path((app, stream)): Path<(String, String)>,
) -> Response {
    let (clean_stream, _) = strip_msf_suffix(&stream);
    if StreamKey::new(&app, clean_stream).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            "invalid stream path",
        )
            .into_response();
    }
    html_response(render_publish_html(
        &app,
        clean_stream,
        state.quic_port,
        state.is_self_signed,
    ))
}

fn html_response(body: String) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    )
        .into_response()
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_js_string(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

/// Renders the standalone HTML5 WebTransport + WebCodecs low-latency player page.
pub fn render_watch_html(app: &str, stream: &str, quic_port: u16, is_self_signed: bool) -> String {
    let app_html = escape_html(app);
    let stream_html = escape_html(stream);
    let app_json = escape_js_string(app);
    let stream_json = escape_js_string(stream);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>xiu MoQ Player — {app_html}/{stream_html}</title>
<style>{SHARED_CSS}</style>
</head>
<body>
<div class="wrap">
  <div class="bar">
    <div class="title">
      <span>xiu MoQ Player</span>
      <span class="badge">moqt-22 · MSF-01 · LOC-04</span>
      <span class="badge">{app_html}/{stream_html}</span>
    </div>
    <div class="controls">
      <button id="btnPlay" class="primary">Connect &amp; Play</button>
      <button id="btnAudio">Unmute Audio</button>
      <button id="btnStop" class="danger" disabled>Disconnect</button>
      <a href="/{app_html}/{stream_html}/publish">Open Publisher →</a>
    </div>
  </div>
  <div class="stage"><canvas id="screen" width="1280" height="720"></canvas></div>
  <div class="stats">
    <div class="stat"><div class="k">State</div><div class="v" id="stState">Idle</div></div>
    <div class="stat"><div class="k">Video Codec</div><div class="v" id="stVCodec">-</div></div>
    <div class="stat"><div class="k">Audio Codec</div><div class="v" id="stACodec">-</div></div>
    <div class="stat"><div class="k">Resolution / FPS</div><div class="v" id="stRes">-</div></div>
    <div class="stat"><div class="k">Bitrate</div><div class="v" id="stBitrate">0 kbps</div></div>
    <div class="stat"><div class="k">Frames (V / A)</div><div class="v" id="stFrames">0 / 0</div></div>
  </div>
  <div class="log" id="logBox"></div>
</div>
<script>
{MOQT22_WIRE_JS}
const APP = {app_json};
const STREAM = {stream_json};
const QUIC_PORT = {quic_port};
const SELF_SIGNED = {is_self_signed};

const canvas = document.getElementById("screen");
const ctx2d = canvas.getContext("2d");
const logBox = document.getElementById("logBox");
let activeSession = null;
let vDec = null, aDec = null, audioCtx = null, nextAudioTime = 0, audioMuted = true;
let vFrames = 0, aFrames = 0, fpsCounter = 0, bytesCounter = 0, statsTimer = null;

function log(msg) {{
  const ts = new Date().toISOString().slice(11, 23);
  logBox.textContent += `[${{ts}}] ${{msg}}\n`;
  logBox.scrollTop = logBox.scrollHeight;
}}
function setStat(id, val) {{ document.getElementById(id).textContent = val; }}

function ensureAudioContext(sampleRate) {{
  if (!audioCtx) {{
    const AC = window.AudioContext || window.webkitAudioContext;
    if (AC) audioCtx = new AC({{ sampleRate: sampleRate || 48000, latencyHint: "interactive" }});
    nextAudioTime = 0;
  }}
  if (audioCtx && !audioMuted && audioCtx.state === "suspended") audioCtx.resume();
}}

function renderAudioData(audioData) {{
  try {{
    if (!audioCtx || audioMuted || audioCtx.state !== "running") return;
    const ch = audioData.numberOfChannels;
    const frames = audioData.numberOfFrames;
    const sr = audioData.sampleRate;
    const buf = audioCtx.createBuffer(ch, frames, sr);
    const fmt = audioData.format || "f32-planar";
    if (fmt.endsWith("-planar")) {{
      for (let c = 0; c < ch; c++) {{
        const tmp = new Float32Array(frames);
        audioData.copyTo(tmp, {{ planeIndex: c, format: "f32-planar" }});
        buf.copyToChannel(tmp, c);
      }}
    }} else {{
      const inter = new Float32Array(frames * ch);
      audioData.copyTo(inter, {{ planeIndex: 0, format: "f32" }});
      for (let c = 0; c < ch; c++) {{
        const dst = buf.getChannelData(c);
        for (let i = 0; i < frames; i++) dst[i] = inter[i * ch + c];
      }}
    }}
    const src = audioCtx.createBufferSource();
    src.buffer = buf;
    src.connect(audioCtx.destination);
    const now = audioCtx.currentTime;
    if (nextAudioTime < now + 0.005 || nextAudioTime > now + 0.35) nextAudioTime = now + 0.03;
    src.start(nextAudioTime);
    nextAudioTime += buf.duration;
  }} finally {{
    audioData.close();
  }}
}}

async function subscribeTrack(wt, reqId, ns, trackName) {{
  const bi = await wt.createBidirectionalStream();
  const w = bi.writable.getWriter();
  await w.write(encodeSubscribe(reqId, ns, trackName));
  const r = new StreamReader(bi.readable);
  const resp = await r.readFrame();
  if (!resp) throw new Error("empty SUBSCRIBE response for " + trackName);
  if (resp.msgType === 0x05) {{
    const c = new BufCursor(resp.body);
    const code = c.readVarint(); c.readVarint();
    throw new Error(`SUBSCRIBE ${{trackName}} rejected (0x${{code.toString(16)}}): ${{c.readStr()}}`);
  }}
  if (resp.msgType !== 0x04) throw new Error("unexpected SUBSCRIBE response type 0x" + resp.msgType.toString(16));
  const alias = new BufCursor(resp.body).readVarint();
  return {{ alias, bi, writer: w, reader: r }};
}}

async function startPlay() {{
  await stopPlay();
  if (!("WebTransport" in window) || !("VideoDecoder" in window)) {{
    setStat("stState", "Unsupported");
    log("ERROR: Browser lacks WebTransport or WebCodecs (use Chromium / Chrome over localhost or HTTPS).");
    return;
  }}
  document.getElementById("btnPlay").disabled = true;
  document.getElementById("btnStop").disabled = false;
  setStat("stState", "Connecting...");

  const wtUrl = `https://${{location.hostname}}:${{QUIC_PORT}}/${{encodeURIComponent(APP)}}/${{encodeURIComponent(STREAM)}}${{location.search}}`;
  const ns = [APP, STREAM + ".msf"];
  const aliasHandlers = new Map();
  const pendingWaiters = new Map();

  function registerAlias(alias, fn) {{
    aliasHandlers.set(alias, fn);
    const waiters = pendingWaiters.get(alias);
    if (waiters) {{ pendingWaiters.delete(alias); for (const res of waiters) res(fn); }}
  }}
  function waitForAlias(alias) {{
    if (aliasHandlers.has(alias)) return Promise.resolve(aliasHandlers.get(alias));
    return new Promise((resolve) => {{
      const arr = pendingWaiters.get(alias) || [];
      arr.push(resolve);
      pendingWaiters.set(alias, arr);
      setTimeout(() => resolve(null), 1500);
    }});
  }}

  try {{
    log("Connecting WebTransport -> " + wtUrl);
    const {{ wt, ctrlWriter }} = await openMoqTransport(wtUrl, SELF_SIGNED);
    activeSession = {{ wt, ctrlWriter, subs: [] }};
    setStat("stState", "Handshaking");

    // Dispatch every incoming unidirectional stream in its own async task (Pitfall #4 anti-deadlock!)
    (async () => {{
      for await (const readable of wt.incomingUnidirectionalStreams) {{
        (async () => {{
          try {{
            const sr = new StreamReader(readable);
            const firstType = await sr.readVarint();
            if (firstType === null) return;
            if (firstType === 0x2f00) {{
              const lenB = await sr.readExact(2);
              await sr.readExact((lenB[0] << 8) | lenB[1]);
              log("Received server SETUP (moqt-22)");
              while (true) {{
                const f = await sr.readFrame();
                if (!f) break;
                if (f.msgType === 0x10) log("Server sent GOAWAY");
              }}
              return;
            }}
            const stripped = firstType & ~0x40;
            const hasPrio = stripped >= 0x10 && stripped <= 0x1d;
            const base = hasPrio ? stripped : stripped - 0x20;
            if (base < 0x10 || base > 0x1d) return;
            const hasExt = (base & 0x01) !== 0;
            const hasSub = (base & 0x04) !== 0;
            const trackAlias = await sr.readVarint();
            const groupId = await sr.readVarint();
            if (hasSub) await sr.readVarint();
            if (hasPrio) await sr.readU8();

            const handler = await waitForAlias(trackAlias);
            if (!handler) return;

            let prevObj = null;
            while (true) {{
              const idDelta = await sr.readVarint();
              if (idDelta === null) break;
              const objId = prevObj === null ? idDelta : prevObj + idDelta + 1;
              prevObj = objId;
              if (hasExt) {{
                const extLen = await sr.readVarint();
                if (extLen > 0) await sr.readExact(extLen);
              }}
              const payLen = await sr.readVarint();
              if (payLen === 0) {{
                const st = await sr.readVarint();
                if (st === 0x03 || st === 0x04) break;
                continue;
              }}
              const payload = await sr.readExact(payLen);
              bytesCounter += payload.length;
              handler(groupId, objId, payload);
            }}
          }} catch (_) {{}}
        }})();
      }}
    }})().catch(() => {{}});

    let nextReqId = 0;
    const allocReq = () => {{ const id = nextReqId; nextReqId += 2; return id; }};

    const catSub = await subscribeTrack(wt, allocReq(), ns, "catalog");
    activeSession.subs.push(catSub);
    log("Subscribed to MSF catalog (alias=" + catSub.alias + ")");

    registerAlias(catSub.alias, async (_gid, _oid, rawJson) => {{
      try {{
        const cat = JSON.parse(TD.decode(rawJson));
        log("MSF catalog (" + (cat.version || "draft-01") + "): " + cat.tracks.map(t => `${{t.name}}:${{t.codec}}`).join(", "));
        const initMap = new Map();
        for (const item of (cat.initDataList || [])) {{
          if (item.id && item.data) initMap.set(item.id, b64ToBytes(item.data));
        }}
        const resolveInit = (t) => t.initRef ? initMap.get(t.initRef) : (t.initData ? b64ToBytes(t.initData) : null);

        const vTrack = cat.tracks.find(t => t.role === "video" || t.name === "video");
        if (vTrack && !vDec) {{
          setStat("stVCodec", vTrack.codec || "video");
          const vCfg = {{ codec: vTrack.codec, optimizeForLatency: true }};
          const vInit = resolveInit(vTrack);
          if (vInit) vCfg.description = vInit;
          if (vTrack.width) vCfg.codedWidth = vTrack.width;
          if (vTrack.height) vCfg.codedHeight = vTrack.height;

          let gotKey = false, latestGroupId = -1, recoveryNeeded = true, recoveryFloorUs = null;
          function createVideoDecoder() {{
            const dec = new VideoDecoder({{
              output: (frame) => {{
                if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {{
                  canvas.width = frame.displayWidth; canvas.height = frame.displayHeight;
                }}
                ctx2d.drawImage(frame, 0, 0);
                frame.close();
                vFrames++; fpsCounter++;
                setStat("stFrames", `${{vFrames}} / ${{aFrames}}`);
              }},
              error: (e) => {{
                log("VideoDecoder error (recovering on next keyframe): " + e.message);
                gotKey = false;
                recoveryNeeded = true;
                recoveryFloorUs = null;
                if (vDec === dec) {{
                  try {{ dec.close(); }} catch (_) {{}}
                  if (activeSession) {{
                    try {{ vDec = createVideoDecoder(); }} catch (_) {{ vDec = null; }}
                  }} else {{
                    vDec = null;
                  }}
                }}
              }},
            }});
            dec.configure(vCfg);
            return dec;
          }}
          vDec = createVideoDecoder();

          const vSub = await subscribeTrack(wt, allocReq(), ns, vTrack.name);
          activeSession.subs.push(vSub);
          registerAlias(vSub.alias, (groupId, objId, locBytes) => {{
            const {{ ptsUs, payload }} = decodeLocPayload(locBytes);
            if (!payload.length || !vDec || vDec.state !== "configured") return;
            if (groupId < latestGroupId) return;
            if (latestGroupId >= 0 && groupId > latestGroupId + 1) recoveryNeeded = true;
            latestGroupId = groupId;
            const isKey = objId === 0;
            if (isKey) {{
              gotKey = true;
              recoveryFloorUs = recoveryNeeded ? ptsUs : null;
              recoveryNeeded = false;
            }}
            if (!gotKey) return;
            if (!isKey && recoveryFloorUs !== null && ptsUs < recoveryFloorUs) return;
            try {{
              vDec.decode(new EncodedVideoChunk({{ type: isKey ? "key" : "delta", timestamp: ptsUs, data: payload }}));
            }} catch (e) {{
              log("VideoDecoder decode failed: " + e.message);
              gotKey = false;
              recoveryNeeded = true;
            }}
          }});
        }}

        const aTrack = cat.tracks.find(t => t.role === "audio" || t.name === "audio");
        if (aTrack && !aDec && "AudioDecoder" in window) {{
          setStat("stACodec", aTrack.codec || "audio");
          const sr = aTrack.samplerate || 48000;
          const ch = parseInt(aTrack.channelConfig || "2", 10) || 2;
          ensureAudioContext(sr);
          aDec = new AudioDecoder({{
            output: (ad) => {{ aFrames++; setStat("stFrames", `${{vFrames}} / ${{aFrames}}`); renderAudioData(ad); }},
            error: (e) => log("AudioDecoder error: " + e.message),
          }});
          const aInit = resolveInit(aTrack);
          let aCfg = {{ codec: aTrack.codec, sampleRate: sr, numberOfChannels: ch }};
          if (aInit && aTrack.codec !== "opus") aCfg.description = aInit;
          if (aInit && aTrack.codec === "opus") {{
            const sup = await AudioDecoder.isConfigSupported(aCfg).catch(() => ({{ supported: false }}));
            if (!sup.supported) aCfg.description = aInit;
          }}
          aDec.configure(aCfg);

          const aSub = await subscribeTrack(wt, allocReq(), ns, aTrack.name);
          activeSession.subs.push(aSub);
          registerAlias(aSub.alias, (_g, _o, locBytes) => {{
            const {{ ptsUs, payload }} = decodeLocPayload(locBytes);
            if (!payload.length || !aDec || aDec.state !== "configured") return;
            aDec.decode(new EncodedAudioChunk({{ type: "key", timestamp: ptsUs, data: payload }}));
          }});
        }}
        setStat("stState", "Live");
      }} catch (e) {{ log("Catalog setup error: " + e.message); }}
    }});

    statsTimer = setInterval(() => {{
      const kbps = Math.round((bytesCounter * 8) / 1000);
      bytesCounter = 0;
      const fps = fpsCounter;
      fpsCounter = 0;
      setStat("stBitrate", kbps + " kbps");
      if (vFrames > 0) setStat("stRes", `${{canvas.width}}x${{canvas.height}} @ ${{fps}} fps`);
    }}, 1000);

    wt.closed.then(() => {{ log("WebTransport session closed"); stopPlay(); }}).catch(() => stopPlay());
  }} catch (err) {{
    log("Connection failed: " + err.message);
    setStat("stState", "Error");
    await stopPlay();
  }}
}}

async function stopPlay() {{
  if (statsTimer) {{ clearInterval(statsTimer); statsTimer = null; }}
  if (vDec) {{ try {{ vDec.close(); }} catch (_) {{}} vDec = null; }}
  if (aDec) {{ try {{ aDec.close(); }} catch (_) {{}} aDec = null; }}
  if (activeSession) {{
    try {{ activeSession.wt.close(); }} catch (_) {{}}
    activeSession = null;
  }}
  vFrames = 0; aFrames = 0; fpsCounter = 0; bytesCounter = 0;
  document.getElementById("btnPlay").disabled = false;
  document.getElementById("btnStop").disabled = true;
  if (document.getElementById("stState").textContent !== "Error") setStat("stState", "Stopped");
}}

document.getElementById("btnPlay").onclick = startPlay;
document.getElementById("btnStop").onclick = stopPlay;
document.getElementById("btnAudio").onclick = () => {{
  audioMuted = !audioMuted;
  ensureAudioContext(48000);
  if (audioCtx && !audioMuted) audioCtx.resume();
  document.getElementById("btnAudio").textContent = audioMuted ? "Unmute Audio" : "Mute Audio";
}};
</script>
</body>
</html>
"#
    )
}

/// Renders the standalone HTML5 WebTransport + WebCodecs camera / screen publisher page.
pub fn render_publish_html(
    app: &str,
    stream: &str,
    quic_port: u16,
    is_self_signed: bool,
) -> String {
    let app_html = escape_html(app);
    let stream_html = escape_html(stream);
    let app_json = escape_js_string(app);
    let stream_json = escape_js_string(stream);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>xiu MoQ Publisher — {app_html}/{stream_html}</title>
<style>{SHARED_CSS}</style>
</head>
<body>
<div class="wrap">
  <div class="bar">
    <div class="title">
      <span>xiu MoQ Publisher</span>
      <span class="badge">PUBLISH_NAMESPACE · MSF-01 · LOC-04</span>
      <span class="badge">{app_html}/{stream_html}</span>
    </div>
    <div class="controls">
      <select id="selSource">
        <option value="camera">Camera + Mic</option>
        <option value="screen">Screen Share</option>
        <option value="file">Local File (MP4/WebM)</option>
      </select>
      <span id="fileOpts" style="display:none;align-items:center;gap:8px">
        <input type="file" id="fileInput" accept="video/*,.mp4,.m4v,.mov,.webm,.mkv" />
        <label><input type="checkbox" id="chkLoop" checked /> Loop</label>
      </span>
      <select id="selCodec">
        <option value="avc1.42E01F">H.264 (avc1)</option>
        <option value="hvc1.1.6.L93.B0">H.265 (hvc1)</option>
        <option value="av01.0.04M.08">AV1 (av01)</option>
      </select>
      <select id="selRes">
        <option value="1280x720">1280x720 @ 30fps</option>
        <option value="640x360">640x360 @ 30fps</option>
        <option value="1920x1080">1920x1080 @ 30fps</option>
      </select>
      <button id="btnPub" class="primary">Start Publish</button>
      <button id="btnStop" class="danger" disabled>Stop</button>
      <a href="/{app_html}/{stream_html}" target="_blank">Open Player →</a>
    </div>
  </div>
  <div class="stage"><video id="preview" autoplay muted playsinline></video></div>
  <div class="stats">
    <div class="stat"><div class="k">State</div><div class="v" id="stState">Idle</div></div>
    <div class="stat"><div class="k">Video Track</div><div class="v" id="stVideo">-</div></div>
    <div class="stat"><div class="k">Audio Track</div><div class="v" id="stAudio">-</div></div>
    <div class="stat"><div class="k">GOPs / Video Objects</div><div class="v" id="stGops">0 / 0</div></div>
    <div class="stat"><div class="k">Out Bitrate</div><div class="v" id="stBitrate">0 kbps</div></div>
  </div>
  <div class="log" id="logBox"></div>
</div>
<script>
{MOQT22_WIRE_JS}
const APP = {app_json};
const STREAM = {stream_json};
const QUIC_PORT = {quic_port};
const SELF_SIGNED = {is_self_signed};

const preview = document.getElementById("preview");
const logBox = document.getElementById("logBox");
let pubCtx = null;
let fileCleanup = null;

const selSource = document.getElementById("selSource");
selSource.onchange = () => {{
  document.getElementById("fileOpts").style.display = selSource.value === "file" ? "inline-flex" : "none";
}};

// Plays a local video file in a detached <video> element and turns it into a MediaStream:
// video via captureStream(), audio via WebAudio (so the file is not played on local speakers).
async function openFileSource(file, loop) {{
  const url = URL.createObjectURL(file);
  const v = document.createElement("video");
  v.src = url; v.loop = loop; v.playsInline = true; v.preload = "auto";
  v.muted = false; v.volume = 1;
  let cap = null, actx = null;
  const cleanup = () => {{
    v.onended = null;
    try {{ v.pause(); }} catch (_) {{}}
    if (cap) for (const t of cap.getTracks()) t.stop();
    v.removeAttribute("src");
    try {{ v.load(); }} catch (_) {{}}
    URL.revokeObjectURL(url);
    if (actx) {{ actx.close().catch(() => {{}}); actx = null; }}
  }};
  try {{
    await new Promise((resolve, reject) => {{
      v.onloadedmetadata = resolve;
      v.onerror = () => reject(new Error("Browser cannot decode this file (unsupported container/codec)"));
    }});
    if (!v.videoWidth || !v.videoHeight) throw new Error("File has no video track");
    if (v.captureStream) cap = v.captureStream();
    else if (v.mozCaptureStream) cap = v.mozCaptureStream();
    else throw new Error("HTMLMediaElement.captureStream() is not supported by this browser");
    actx = new (window.AudioContext || window.webkitAudioContext)();
    const dest = actx.createMediaStreamDestination();
    actx.createMediaElementSource(v).connect(dest);
    await v.play();
    await actx.resume();
    if (!cap.getVideoTracks().length || !cap.getAudioTracks().length) {{
      await new Promise((r) => setTimeout(r, 300)); // captured tracks may appear slightly after play()
    }}
    const vTrack = cap.getVideoTracks()[0];
    if (!vTrack) throw new Error("captureStream() produced no video track");
    const hasFileAudio = cap.getAudioTracks().length > 0;
    const media = new MediaStream(hasFileAudio ? [vTrack, ...dest.stream.getAudioTracks()] : [vTrack]);
    return {{ media, cleanup, video: v, srcW: v.videoWidth, srcH: v.videoHeight, hasFileAudio }};
  }} catch (e) {{
    cleanup();
    throw e;
  }}
}}

function log(msg) {{
  const ts = new Date().toISOString().slice(11, 23);
  logBox.textContent += `[${{ts}}] ${{msg}}\n`;
  logBox.scrollTop = logBox.scrollHeight;
}}
function setStat(id, val) {{ document.getElementById(id).textContent = val; }}

async function startPublish() {{
  await stopPublish();
  if (!("WebTransport" in window) || !("VideoEncoder" in window)) {{
    setStat("stState", "Unsupported");
    log("ERROR: Browser lacks WebTransport or WebCodecs VideoEncoder.");
    return;
  }}
  document.getElementById("btnPub").disabled = true;
  document.getElementById("btnStop").disabled = false;
  setStat("stState", "Acquiring Media...");

  const [wStr, hStr] = document.getElementById("selRes").value.split("x");
  let width = parseInt(wStr, 10), height = parseInt(hStr, 10);
  const fps = 30;
  const codec = document.getElementById("selCodec").value;
  const sourceKind = selSource.value;

  try {{
    let media;
    if (sourceKind === "file") {{
      const file = document.getElementById("fileInput").files[0];
      if (!file) throw new Error("Please choose a local video file first");
      const src = await openFileSource(file, document.getElementById("chkLoop").checked);
      fileCleanup = src.cleanup;
      media = src.media;
      // Fit the source into the selected resolution box, keep aspect ratio, never upscale, even dimensions
      const scale = Math.min(1, width / src.srcW, height / src.srcH);
      width = Math.max(2, Math.round((src.srcW * scale) / 2) * 2);
      height = Math.max(2, Math.round((src.srcH * scale) / 2) * 2);
      src.video.onended = () => {{ log("Local file playback ended"); stopPublish(); }};
      const dur = Number.isFinite(src.video.duration) ? `${{src.video.duration.toFixed(1)}}s` : "unknown";
      log(`Local file: ${{file.name}} (${{src.srcW}}x${{src.srcH}}, ${{dur}}, audio=${{src.hasFileAudio ? "yes" : "no"}}) -> encode ${{width}}x${{height}}`);
    }} else {{
      media = sourceKind === "screen"
        ? await navigator.mediaDevices.getDisplayMedia({{ video: {{ width, height, frameRate: fps }}, audio: true }})
        : await navigator.mediaDevices.getUserMedia({{ video: {{ width, height, frameRate: fps }}, audio: true }});
    }}
    preview.srcObject = media;

    const wtUrl = `https://${{location.hostname}}:${{QUIC_PORT}}/${{encodeURIComponent(APP)}}/${{encodeURIComponent(STREAM)}}/publish${{location.search}}`;
    const ns = [APP, STREAM + ".msf"];
    log("Connecting WebTransport -> " + wtUrl);
    const {{ wt, ctrlWriter }} = await openMoqTransport(wtUrl, SELF_SIGNED);

    // Watch server Control stream (SETUP + GOAWAY on REST API kick)
    (async () => {{
      for await (const readable of wt.incomingUnidirectionalStreams) {{
        (async () => {{
          const sr = new StreamReader(readable);
          while (true) {{
            const f = await sr.readFrame();
            if (!f) break;
            if (f.msgType === 0x10) {{ log("Server sent GOAWAY (stream kicked/closing)"); stopPublish(); }}
          }}
        }})().catch(() => {{}});
      }}
    }})().catch(() => {{}});

    const hasAudio = media.getAudioTracks().length > 0 && "AudioEncoder" in window;
    let videoAlias = null, audioAlias = null;
    let vWriter = null, vGroupId = 0, vObjIdx = 0, vTotal = 0, aWriter = null, aGroupId = 0, aObjIdx = 0, lastAudioGroupMs = 0;
    let vSendChain = Promise.resolve(), aSendChain = Promise.resolve();
    let vBaseUs = null, aBaseUs = null;
    function normalizeVideoTsUs(ts) {{
      if (vBaseUs === null) {{
        vBaseUs = (aBaseUs !== null && Math.abs(ts - aBaseUs) < 5_000_000) ? aBaseUs : ts;
      }}
      return Math.max(0, Math.round(ts - vBaseUs));
    }}
    function normalizeAudioTsUs(ts) {{
      if (aBaseUs === null) {{
        aBaseUs = (vBaseUs !== null && Math.abs(ts - vBaseUs) < 5_000_000) ? vBaseUs : ts;
      }}
      return Math.max(0, Math.round(ts - aBaseUs));
    }}
    let bytesOut = 0, forceKeyframe = true, lastVideoPtsUs = null, warnedReorder = false;
    let resolveFirstConfig;
    const firstConfigReady = new Promise((r) => {{ resolveFirstConfig = r; }});
    let catalogConfig = {{ codec, width, height, initB64: null }};
    let audioConfig = {{ sampleRate: 48000, channels: 2, configured: false, failed: false }};

    const vEnc = new VideoEncoder({{
      output: (chunk, meta) => {{
        if (meta && meta.decoderConfig) {{
          const dc = meta.decoderConfig;
          if (dc.codec) catalogConfig.codec = dc.codec;
          if (dc.codedWidth) catalogConfig.width = dc.codedWidth;
          if (dc.codedHeight) catalogConfig.height = dc.codedHeight;
          if (dc.description) catalogConfig.initB64 = bytesToB64(new Uint8Array(dc.description));
          resolveFirstConfig();
        }} else {{
          resolveFirstConfig();
        }}
        if (videoAlias === null) return;
        const alias = videoAlias;
        const isKey = chunk.type === "key";
        const ptsUs = normalizeVideoTsUs(chunk.timestamp);
        if (lastVideoPtsUs !== null && ptsUs < lastVideoPtsUs && !warnedReorder) {{
          warnedReorder = true;
          log("WARN: VideoEncoder emitted reordered frames (B-frames/Open-GOP) despite realtime mode");
        }}
        lastVideoPtsUs = ptsUs;
        const raw = new Uint8Array(chunk.byteLength);
        chunk.copyTo(raw);
        vSendChain = vSendChain.then(async () => {{
          if (!running) return;
          if (!isKey && !vWriter) return;
          if (isKey || !vWriter) {{
            if (vWriter) {{ try {{ await vWriter.close(); }} catch (_) {{}} }}
            const uni = await wt.createUnidirectionalStream();
            vWriter = uni.getWriter();
            await vWriter.write(encodeGroupHeader(alias, vGroupId++, 128));
            vObjIdx = 0;
          }}
          const pkt = encodeLocObject(0, ptsUs, raw);
          vObjIdx++; vTotal++; bytesOut += pkt.length;
          await vWriter.write(pkt);
          setStat("stGops", `${{vGroupId}} / ${{vTotal}}`);
        }}).catch(() => {{}});
      }},
      error: (e) => log("VideoEncoder error: " + e.message),
    }});

    const encCfg = {{ codec, width, height, bitrate: width >= 1920 ? 3_500_000 : 1_500_000, bitrateMode: "constant", framerate: fps, latencyMode: "realtime" }};
    if (codec.startsWith("avc1")) encCfg.avc = {{ format: "avc" }};
    if (codec.startsWith("hvc1")) encCfg.hevc = {{ format: "hevc" }};
    vEnc.configure(encCfg);
    setStat("stVideo", `${{codec}} (${{width}}x${{height}})`);

    let aEnc = null, capAudioCtx = null;
    if (hasAudio) {{
      aEnc = new AudioEncoder({{
        output: (chunk) => {{
          if (audioAlias === null) return;
          const alias = audioAlias;
          const ptsUs = normalizeAudioTsUs(chunk.timestamp);
          const raw = new Uint8Array(chunk.byteLength);
          chunk.copyTo(raw);
          aSendChain = aSendChain.then(async () => {{
            if (!running) return;
            const nowMs = performance.now();
            if (!aWriter || nowMs - lastAudioGroupMs >= 1000) {{
              if (aWriter) {{ try {{ await aWriter.close(); }} catch (_) {{}} }}
              const uni = await wt.createUnidirectionalStream();
              aWriter = uni.getWriter();
              await aWriter.write(encodeGroupHeader(alias, aGroupId++, 32));
              aObjIdx = 0; lastAudioGroupMs = nowMs;
            }}
            const pkt = encodeLocObject(0, ptsUs, raw);
            aObjIdx++; bytesOut += pkt.length;
            await aWriter.write(pkt);
          }}).catch(() => {{}});
        }},
        error: (e) => {{
          audioConfig.failed = true;
          log("AudioEncoder error: " + e.message);
        }},
      }});
      setStat("stAudio", "opus (detecting...)");
    }} else {{
      setStat("stAudio", "none");
    }}

    // Pump camera/screen video frames into VideoEncoder
    let running = true, frameCount = 0;
    const vTrack = media.getVideoTracks()[0];
    if ("MediaStreamTrackProcessor" in window) {{
      const proc = new MediaStreamTrackProcessor({{ track: vTrack }});
      const reader = proc.readable.getReader();
      (async () => {{
        while (running) {{
          const {{ value: vf, done }} = await reader.read();
          if (done || !vf) break;
          const kf = forceKeyframe || (frameCount % fps === 0);
          if (vEnc.state === "configured" && (kf || vEnc.encodeQueueSize <= 4)) {{
            forceKeyframe = false; frameCount++;
            vEnc.encode(vf, {{ keyFrame: kf }});
          }}
          vf.close();
        }}
      }})().catch(() => {{}});
    }} else {{
      const offCanvas = document.createElement("canvas");
      offCanvas.width = width; offCanvas.height = height;
      const offCtx = offCanvas.getContext("2d");
      const baseUs = performance.now() * 1000;
      const iv = setInterval(() => {{
        if (!running || vEnc.state !== "configured") {{ clearInterval(iv); return; }}
        offCtx.drawImage(preview, 0, 0, width, height);
        const ts = Math.round(performance.now() * 1000 - baseUs);
        const vf = new VideoFrame(offCanvas, {{ timestamp: ts }});
        const kf = forceKeyframe || (frameCount % fps === 0);
        forceKeyframe = false; frameCount++;
        vEnc.encode(vf, {{ keyFrame: kf }});
        vf.close();
      }}, Math.round(1000 / fps));
    }}

    if (hasAudio && aEnc) {{
      const aTrack = media.getAudioTracks()[0];
      if ("MediaStreamTrackProcessor" in window) {{
        const proc = new MediaStreamTrackProcessor({{ track: aTrack }});
        const reader = proc.readable.getReader();
        (async () => {{
          while (running) {{
            const {{ value: ad, done }} = await reader.read();
            if (done || !ad) break;
            if (!audioConfig.configured && !audioConfig.failed && aEnc.state !== "closed") {{
              const sr = ad.sampleRate || 48000;
              const ch = ad.numberOfChannels || 1;
              audioConfig.sampleRate = sr;
              audioConfig.channels = ch;
              audioConfig.configured = true;
              aEnc.configure({{ codec: "opus", sampleRate: sr, numberOfChannels: ch, bitrate: 64000 }});
              setStat("stAudio", `opus (${{(sr / 1000).toFixed(1).replace(/\.0$/, "")}}kHz / ${{ch}}ch)`);
            }}
            if (aEnc.state === "configured") aEnc.encode(ad);
            ad.close();
          }}
        }})().catch(() => {{}});
      }} else {{
        audioConfig = {{ sampleRate: 48000, channels: 2, configured: true, failed: false }};
        aEnc.configure({{ codec: "opus", sampleRate: 48000, numberOfChannels: 2, bitrate: 64000 }});
        setStat("stAudio", "opus (48kHz / 2ch)");
        capAudioCtx = new (window.AudioContext || window.webkitAudioContext)({{ sampleRate: 48000 }});
        const src = capAudioCtx.createMediaStreamSource(new MediaStream([aTrack]));
        const sp = capAudioCtx.createScriptProcessor(2048, 2, 2);
        let samplesSent = 0;
        sp.onaudioprocess = (ev) => {{
          if (!running || aEnc.state !== "configured") return;
          const n = ev.inputBuffer.length;
          const planar = new Float32Array(n * 2);
          planar.set(ev.inputBuffer.getChannelData(0), 0);
          planar.set(ev.inputBuffer.numberOfChannels > 1 ? ev.inputBuffer.getChannelData(1) : ev.inputBuffer.getChannelData(0), n);
          const ad = new AudioData({{
            format: "f32-planar", sampleRate: 48000, numberOfFrames: n, numberOfChannels: 2,
            timestamp: Math.round((samplesSent * 1000000) / 48000), data: planar,
          }});
          samplesSent += n;
          aEnc.encode(ad);
          ad.close();
        }};
        src.connect(sp); sp.connect(capAudioCtx.destination);
      }}
    }}

    await firstConfigReady;

    // Announce PUBLISH_NAMESPACE (0x06) on Bidi stream #0
    const pubBi = await wt.createBidirectionalStream();
    const pubW = pubBi.writable.getWriter();
    await pubW.write(encodePublishNamespace(0, ns));
    const pubR = new StreamReader(pubBi.readable);
    const pubResp = await pubR.readFrame();
    if (!pubResp || pubResp.msgType !== 0x07) {{
      throw new Error("PUBLISH_NAMESPACE rejected by server");
    }}
    log("PUBLISH_NAMESPACE accepted for " + ns.join("/"));

    // Serve incoming reverse SUBSCRIBEs ("catalog", "video", "audio") from xmoq
    (async () => {{
      for await (const bi of wt.incomingBidirectionalStreams) {{
        (async () => {{
          const r = new StreamReader(bi.readable);
          const f = await r.readFrame();
          if (!f || f.msgType !== 0x03) return;
          const c = new BufCursor(f.body);
          c.readVarint(); // server odd RequestId
          const nsCnt = c.readVarint();
          for (let i = 0; i < nsCnt; i++) c.readStr();
          const trackName = c.readStr();
          const w = bi.writable.getWriter();

          if (trackName === "catalog") {{
            await w.write(encodeSubscribeOk(0));
            const tracks = [];
            const initDataList = [];
            const vt = {{
              name: "video", packaging: "loc", isLive: true, role: "video",
              codec: catalogConfig.codec, width: catalogConfig.width, height: catalogConfig.height,
              renderGroup: 1, maxGrpSapStartingType: 1,
            }};
            if (catalogConfig.initB64) {{
              initDataList.push({{ id: "init0", type: "inline", data: catalogConfig.initB64 }});
              vt.initRef = "init0";
            }}
            tracks.push(vt);
            if (hasAudio && !audioConfig.failed) {{
              tracks.push({{
                name: "audio", packaging: "loc", isLive: true, role: "audio",
                codec: "opus", samplerate: audioConfig.sampleRate, channelConfig: String(audioConfig.channels), renderGroup: 1,
              }});
            }}
            const catJson = TE.encode(JSON.stringify({{
              version: "draft-01", generatedAt: Date.now(), tracks,
              ...(initDataList.length ? {{ initDataList }} : {{}}),
            }}));
            const uni = await wt.createUnidirectionalStream();
            const uw = uni.getWriter();
            await uw.write(concatBytes(encodeGroupHeader(0, 0, 0), encodeVarint(0), encodeVarint(catJson.length), catJson));
            await uw.close();
            log("Sent MSF draft-01 catalog");
          }} else if (trackName === "video") {{
            await w.write(encodeSubscribeOk(1));
            videoAlias = 1; forceKeyframe = true;
            log("Server subscribed to video (alias=1)");
          }} else if (trackName === "audio") {{
            await w.write(encodeSubscribeOk(2));
            audioAlias = 2;
            log("Server subscribed to audio (alias=2)");
          }}
        }})().catch((e) => log("Reverse SUBSCRIBE error: " + e.message));
      }}
    }})().catch(() => {{}});

    const statsIv = setInterval(() => {{
      setStat("stBitrate", Math.round((bytesOut * 8) / 1000) + " kbps");
      bytesOut = 0;
    }}, 1000);

    pubCtx = {{
      stop: async () => {{
        running = false;
        clearInterval(statsIv);
        for (const t of media.getTracks()) t.stop();
        preview.srcObject = null;
        try {{ vEnc.close(); }} catch (_) {{}}
        if (aEnc) {{ try {{ aEnc.close(); }} catch (_) {{}} }}
        if (capAudioCtx) {{ try {{ await capAudioCtx.close(); }} catch (_) {{}} }}
        try {{ wt.close(); }} catch (_) {{}}
      }},
    }};
    setStat("stState", "Publishing");
    wt.closed.then(() => {{ log("WebTransport closed"); stopPublish(); }}).catch(() => stopPublish());
  }} catch (err) {{
    log("Publish failed: " + err.message);
    setStat("stState", "Error");
    await stopPublish();
  }}
}}

async function stopPublish() {{
  if (pubCtx) {{ const p = pubCtx; pubCtx = null; await p.stop(); }}
  if (fileCleanup) {{ const c = fileCleanup; fileCleanup = null; c(); preview.srcObject = null; }}
  document.getElementById("btnPub").disabled = false;
  document.getElementById("btnStop").disabled = true;
  if (document.getElementById("stState").textContent !== "Error") setStat("stState", "Stopped");
}}

document.getElementById("btnPub").onclick = startPublish;
document.getElementById("btnStop").onclick = stopPublish;
</script>
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_and_publish_pages_embed_escaped_stream_and_moqt22_webcodecs_pipeline() {
        let watch = render_watch_html("live", "cam_01", 4443, true);
        assert!(watch.contains("xiu MoQ Player"));
        assert!(watch.contains("protocols: [\"moqt-22\"]"));
        assert!(watch.contains("serverCertificateHashes"));
        assert!(watch.contains("VideoDecoder"));
        assert!(watch.contains("AudioDecoder"));
        assert!(watch.contains("QUIC_PORT = 4443"));
        assert!(watch.contains("SELF_SIGNED = true"));

        let publish = render_publish_html("live", "cam_01", 4443, false);
        assert!(publish.contains("xiu MoQ Publisher"));
        assert!(publish.contains("encodePublishNamespace"));
        assert!(publish.contains("VideoEncoder"));
        assert!(publish.contains("AudioEncoder"));
        assert!(publish.contains("version: \"draft-01\""));
        assert!(publish.contains("SELF_SIGNED = false"));
        assert!(publish.contains("<option value=\"file\">"));
        assert!(publish.contains("captureStream()"));
        assert!(publish.contains("createMediaElementSource"));

        // Verify HTML escaping against XSS characters
        let escaped = render_watch_html("a<b", "c\"d", 4443, true);
        assert!(!escaped.contains("a<b"));
        assert!(escaped.contains("a&lt;b"));
    }
}
