//! Built-in zero-dependency WebRTC WHEP player (`GET /{app}/{stream}`, `GET /`)
//! and WHIP camera/screen/file publisher (`GET /{app}/{stream}/publish`, `GET /publish`),
//! styled to match `xmoq::web_ui`.

const SHARED_CSS: &str = r#"
:root { color-scheme: dark; --bg: #0b0f17; --card: #131a27; --border: #233047; --accent: #38bdf8; --ok: #22c55e; --err: #ef4444; --muted: #94a3b8; }
* { box-sizing: border-box; }
body { margin: 0; font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: var(--bg); color: #e2e8f0; padding: 20px; }
.wrap { max-width: 1040px; margin: 0 auto; display: grid; gap: 14px; }
.bar { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; justify-content: space-between; background: var(--card); border: 1px solid var(--border); border-radius: 10px; padding: 12px 16px; }
.title { font-weight: 650; font-size: 16px; display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.badge { font-size: 12px; padding: 2px 8px; border-radius: 999px; background: #1e293b; border: 1px solid var(--border); color: var(--accent); font-family: ui-monospace, monospace; }
.controls { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
button, select, input { background: #1e293b; color: #f8fafc; border: 1px solid var(--border); border-radius: 6px; padding: 7px 12px; font-size: 13px; }
input[type="text"] { width: 110px; font-family: ui-monospace, monospace; }
input[type="text"].token-input { width: 140px; }
input[type="file"] { max-width: 240px; padding: 5px 8px; }
input[type="checkbox"] { padding: 0; margin: 0; accent-color: var(--accent); }
label { display: inline-flex; align-items: center; gap: 5px; font-size: 13px; cursor: pointer; }
button { cursor: pointer; font-weight: 600; }
button.primary { background: #0284c7; border-color: #38bdf8; }
button.danger { background: #991b1b; border-color: #ef4444; }
button:disabled { opacity: 0.45; cursor: not-allowed; }
.stage { position: relative; background: #05070b; border: 1px solid var(--border); border-radius: 10px; overflow: hidden; aspect-ratio: 16 / 9; display: flex; align-items: center; justify-content: center; }
video { width: 100%; height: 100%; object-fit: contain; display: block; }
.stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 10px; }
.stat { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; }
.stat .k { font-size: 11px; text-transform: uppercase; letter-spacing: 0.04em; color: var(--muted); }
.stat .v { font-size: 15px; font-weight: 600; margin-top: 3px; font-family: ui-monospace, monospace; word-break: break-all; }
.log { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; font-family: ui-monospace, monospace; font-size: 12px; max-height: 150px; overflow-y: auto; color: #cbd5e1; white-space: pre-wrap; }
a { color: var(--accent); text-decoration: none; font-size: 13px; }
"#;

/// Shared RFC 9725 WHIP/WHEP HTTP signaling & Trickle ICE helper embedded in both pages.
const WEBRTC_SIGNALING_JS: &str = r#"
function getPeerConnectionCtor() {
  for (const ctor of [window.RTCPeerConnection, window.webkitRTCPeerConnection, window.mozRTCPeerConnection]) {
    if (typeof ctor === "function") return ctor;
  }
  return null;
}

function buildSignalingUrl(endpoint, app, stream, token) {
  const params = new URLSearchParams(location.search);
  params.set("app", app);
  params.set("stream", stream);
  if (token) params.set("token", token);
  else params.delete("token");
  return `${location.origin}/${endpoint}?${params.toString()}`;
}

function buildPageHref(app, stream, suffix) {
  const base = `/${encodeURIComponent(app)}/${encodeURIComponent(stream)}${suffix}`;
  return location.search ? `${base}${location.search}` : base;
}

function waitForIceGathering(pc, timeoutMs) {
  if (pc.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    let settled = false;
    const done = () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      pc.removeEventListener("icegatheringstatechange", onState);
      pc.removeEventListener("icecandidate", onCand);
      resolve();
    };
    const onState = () => { if (pc.iceGatheringState === "complete") done(); };
    const onCand = (ev) => { if (!ev.candidate) done(); };
    const timer = setTimeout(done, timeoutMs);
    pc.addEventListener("icegatheringstatechange", onState);
    pc.addEventListener("icecandidate", onCand);
  });
}

function formatTrickleIceFrag(candidate) {
  const lines = [];
  if (candidate.sdpMid !== null && candidate.sdpMid !== undefined) {
    lines.push(`a=mid:${candidate.sdpMid}`);
  }
  const c = candidate.candidate.startsWith("a=")
    ? candidate.candidate
    : `a=${candidate.candidate}`;
  lines.push(c);
  return lines.join("\r\n") + "\r\n";
}

function resolveResourceUrl(locationHeader) {
  if (!locationHeader) return null;
  try {
    return new URL(locationHeader, location.origin).toString();
  } catch (_) {
    return locationHeader;
  }
}

async function exchangeSdp(pc, endpoint, app, stream, token, logFn) {
  const url = buildSignalingUrl(endpoint, app, stream, token);
  const trickleQueue = [];
  let resourceUrl = null;
  let etag = null;
  let closed = false;

  const sendTrickle = async (cand) => {
    if (!resourceUrl || closed || !cand || !cand.candidate) return;
    const headers = { "Content-Type": "application/trickle-ice-sdpfrag" };
    if (etag) headers["If-Match"] = etag;
    if (token) headers["Authorization"] = `Bearer ${token}`;
    try {
      await fetch(resourceUrl, { method: "PATCH", headers, body: formatTrickleIceFrag(cand) });
    } catch (_) {}
  };

  pc.addEventListener("icecandidate", (ev) => {
    if (!ev.candidate || !ev.candidate.candidate) return;
    if (resourceUrl) sendTrickle(ev.candidate);
    else trickleQueue.push(ev.candidate);
  });

  const offer = await pc.createOffer();
  await pc.setLocalDescription(offer);
  await waitForIceGathering(pc, 400);

  const localSdp = pc.localDescription ? pc.localDescription.sdp : offer.sdp;
  const headers = { "Content-Type": "application/sdp" };
  if (token) headers["Authorization"] = `Bearer ${token}`;

  logFn(`POST ${endpoint.toUpperCase()} -> /${endpoint}?app=${app}&stream=${stream}`);
  const res = await fetch(url, { method: "POST", headers, body: localSdp });
  if (!res.ok) {
    const errText = (await res.text().catch(() => "")).trim();
    throw new Error(`${endpoint.toUpperCase()} HTTP ${res.status}${errText ? ": " + errText : ""}`);
  }

  resourceUrl = resolveResourceUrl(res.headers.get("Location"));
  etag = res.headers.get("ETag");
  const answerSdp = await res.text();
  await pc.setRemoteDescription({ type: "answer", sdp: answerSdp });
  logFn(`Received ${endpoint.toUpperCase()} SDP answer (HTTP ${res.status})`);

  while (trickleQueue.length) {
    const c = trickleQueue.shift();
    sendTrickle(c);
  }

  return {
    resourceUrl,
    teardown: async () => {
      if (closed) return;
      closed = true;
      if (resourceUrl) {
        const delHeaders = {};
        if (token) delHeaders["Authorization"] = `Bearer ${token}`;
        try {
          await fetch(resourceUrl, { method: "DELETE", headers: delHeaders, keepalive: true });
        } catch (_) {}
      }
    },
  };
}

function formatCodecName(codecStat) {
  if (!codecStat || !codecStat.mimeType) return "-";
  const short = codecStat.mimeType.replace(/^(video|audio)\//i, "");
  return short || codecStat.mimeType;
}
"#;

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
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Renders the standalone HTML5 WebRTC WHEP low-latency player page.
pub fn render_watch_html(app: &str, stream: &str) -> String {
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
<title>xiu WebRTC Player — {app_html}/{stream_html}</title>
<style>{SHARED_CSS}</style>
</head>
<body>
<div class="wrap">
  <div class="bar">
    <div class="title">
      <span>xiu WebRTC Player</span>
      <span class="badge">WHEP · RFC 9725</span>
      <span class="badge" id="streamBadge">{app_html}/{stream_html}</span>
    </div>
    <div class="controls">
      <input type="text" id="inApp" value="{app_html}" placeholder="app" title="App name" />
      <input type="text" id="inStream" value="{stream_html}" placeholder="stream" title="Stream name" />
      <input type="text" id="inToken" class="token-input" value="" placeholder="token (optional)" title="Auth token (optional)" />
      <button id="btnPlay" class="primary">Connect &amp; Play</button>
      <button id="btnAudio">Unmute Audio</button>
      <button id="btnStop" class="danger" disabled>Disconnect</button>
      <a id="linkPub" href="/{app_html}/{stream_html}/publish">Open Publisher →</a>
    </div>
  </div>
  <div class="stage"><video id="screen" autoplay muted playsinline controls></video></div>
  <div class="stats">
    <div class="stat"><div class="k">State</div><div class="v" id="stState">Idle</div></div>
    <div class="stat"><div class="k">Video Codec</div><div class="v" id="stVCodec">-</div></div>
    <div class="stat"><div class="k">Audio Codec</div><div class="v" id="stACodec">-</div></div>
    <div class="stat"><div class="k">Resolution / FPS</div><div class="v" id="stRes">-</div></div>
    <div class="stat"><div class="k">Bitrate</div><div class="v" id="stBitrate">0 kbps</div></div>
    <div class="stat"><div class="k">Packets (V / A)</div><div class="v" id="stPackets">0 / 0</div></div>
  </div>
  <div class="log" id="logBox"></div>
</div>
<script>
{WEBRTC_SIGNALING_JS}
const DEFAULT_APP = {app_json};
const DEFAULT_STREAM = {stream_json};

const videoEl = document.getElementById("screen");
const logBox = document.getElementById("logBox");
const inApp = document.getElementById("inApp");
const inStream = document.getElementById("inStream");
const inToken = document.getElementById("inToken");
const streamBadge = document.getElementById("streamBadge");
const linkPub = document.getElementById("linkPub");

const initToken = new URLSearchParams(location.search).get("token");
if (initToken) inToken.value = initToken;

let activeSession = null;
let statsTimer = null;

function syncStreamLabels() {{
  const app = inApp.value.trim() || DEFAULT_APP;
  const stream = inStream.value.trim() || DEFAULT_STREAM;
  streamBadge.textContent = `${{app}}/${{stream}}`;
  linkPub.href = buildPageHref(app, stream, "/publish");
  document.title = `xiu WebRTC Player — ${{app}}/${{stream}}`;
}}
inApp.oninput = syncStreamLabels;
inStream.oninput = syncStreamLabels;
syncStreamLabels();

function log(msg) {{
  const ts = new Date().toISOString().slice(11, 23);
  logBox.textContent += `[${{ts}}] ${{msg}}\n`;
  logBox.scrollTop = logBox.scrollHeight;
}}
function setStat(id, val) {{ document.getElementById(id).textContent = val; }}

function syncAudioBtn() {{
  document.getElementById("btnAudio").textContent = videoEl.muted ? "Unmute Audio" : "Mute Audio";
}}

async function startPlay() {{
  await stopPlay();
  const PeerConnection = getPeerConnectionCtor();
  if (!PeerConnection) {{
    setStat("stState", "Unsupported");
    log(`ERROR: RTCPeerConnection is not available (typeof=${{typeof window.RTCPeerConnection}}, secureContext=${{window.isSecureContext}}). Check if a browser privacy/VPN extension is blocking WebRTC (try an Incognito window).`);
    return;
  }}

  const app = inApp.value.trim();
  const stream = inStream.value.trim();
  const token = inToken.value.trim();
  if (!app || !stream) {{
    log("ERROR: App and Stream names are required.");
    return;
  }}

  document.getElementById("btnPlay").disabled = true;
  document.getElementById("btnStop").disabled = false;
  setStat("stState", "Connecting...");

  const pc = new PeerConnection({{
    bundlePolicy: "max-bundle",
    rtcpMuxPolicy: "require",
  }});
  const remoteStream = new MediaStream();
  videoEl.srcObject = remoteStream;

  const session = {{ pc, teardown: null, stopped: false }};
  activeSession = session;

  pc.addTransceiver("video", {{ direction: "recvonly" }});
  pc.addTransceiver("audio", {{ direction: "recvonly" }});

  pc.ontrack = (ev) => {{
    if (session.stopped) return;
    log(`Track received: ${{ev.track.kind}} (id=${{ev.track.id}})`);
    remoteStream.addTrack(ev.track);
    videoEl.play().catch(() => {{}});
  }};

  pc.onconnectionstatechange = () => {{
    if (activeSession !== session) return;
    const s = pc.connectionState;
    log("PeerConnection state: " + s);
    if (s === "connected") {{
      setStat("stState", "Live");
    }} else if (s === "failed" || s === "closed") {{
      setStat("stState", s === "failed" ? "Error" : "Stopped");
      stopPlay();
    }} else {{
      setStat("stState", s.charAt(0).toUpperCase() + s.slice(1));
    }}
  }};

  try {{
    const sig = await exchangeSdp(pc, "whep", app, stream, token, log);
    if (session.stopped) {{
      await sig.teardown();
      return;
    }}
    session.teardown = sig.teardown;

    let prevBytes = 0;
    let prevTs = 0;
    statsTimer = setInterval(async () => {{
      if (activeSession !== session || pc.connectionState === "closed") return;
      try {{
        const report = await pc.getStats();
        let totalBytes = 0, vPkts = 0, aPkts = 0, vCodec = "-", aCodec = "-", resText = "-";
        let nowTs = 0;
        report.forEach((s) => {{
          if (s.type === "inbound-rtp") {{
            totalBytes += s.bytesReceived || 0;
            if (s.timestamp > nowTs) nowTs = s.timestamp;
            const codec = s.codecId ? report.get(s.codecId) : null;
            if (s.kind === "video") {{
              vPkts = s.packetsReceived || 0;
              if (codec) vCodec = formatCodecName(codec);
              const w = s.frameWidth || videoEl.videoWidth || 0;
              const h = s.frameHeight || videoEl.videoHeight || 0;
              const fps = s.framesPerSecond !== undefined ? Math.round(s.framesPerSecond) : 0;
              if (w && h) resText = `${{w}}x${{h}} @ ${{fps}} fps`;
            }} else if (s.kind === "audio") {{
              aPkts = s.packetsReceived || 0;
              if (codec) aCodec = formatCodecName(codec);
            }}
          }}
        }});
        if (prevTs > 0 && nowTs > prevTs) {{
          const kbps = Math.round(((totalBytes - prevBytes) * 8) / (nowTs - prevTs));
          setStat("stBitrate", Math.max(0, kbps) + " kbps");
        }}
        prevBytes = totalBytes;
        prevTs = nowTs;
        setStat("stVCodec", vCodec);
        setStat("stACodec", aCodec);
        if (resText !== "-") setStat("stRes", resText);
        setStat("stPackets", `${{vPkts}} / ${{aPkts}}`);
      }} catch (_) {{}}
    }}, 1000);
  }} catch (err) {{
    log("Connection failed: " + err.message);
    setStat("stState", "Error");
    await stopPlay();
  }}
}}

async function stopPlay() {{
  if (statsTimer) {{ clearInterval(statsTimer); statsTimer = null; }}
  if (activeSession) {{
    const s = activeSession;
    activeSession = null;
    s.stopped = true;
    if (s.teardown) await s.teardown();
    try {{ s.pc.close(); }} catch (_) {{}}
  }}
  videoEl.srcObject = null;
  document.getElementById("btnPlay").disabled = false;
  document.getElementById("btnStop").disabled = true;
  if (document.getElementById("stState").textContent !== "Error") setStat("stState", "Stopped");
}}

document.getElementById("btnPlay").onclick = startPlay;
document.getElementById("btnStop").onclick = stopPlay;
document.getElementById("btnAudio").onclick = () => {{
  videoEl.muted = !videoEl.muted;
  if (!videoEl.muted) videoEl.play().catch(() => {{}});
  syncAudioBtn();
}};
videoEl.onvolumechange = syncAudioBtn;
window.addEventListener("beforeunload", () => {{ if (activeSession && activeSession.teardown) activeSession.teardown(); }});
</script>
</body>
</html>
"#
    )
}

/// Renders the standalone HTML5 WebRTC WHIP camera / screen / local-file publisher page.
pub fn render_publish_html(app: &str, stream: &str) -> String {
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
<title>xiu WebRTC Publisher — {app_html}/{stream_html}</title>
<style>{SHARED_CSS}</style>
</head>
<body>
<div class="wrap">
  <div class="bar">
    <div class="title">
      <span>xiu WebRTC Publisher</span>
      <span class="badge">WHIP · RFC 9725</span>
      <span class="badge" id="streamBadge">{app_html}/{stream_html}</span>
    </div>
    <div class="controls">
      <input type="text" id="inApp" value="{app_html}" placeholder="app" title="App name" />
      <input type="text" id="inStream" value="{stream_html}" placeholder="stream" title="Stream name" />
      <input type="text" id="inToken" class="token-input" value="" placeholder="token (optional)" title="Auth token (optional)" />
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
        <option value="h264">H.264</option>
        <option value="h265">H.265 (HEVC)</option>
        <option value="av1">AV1</option>
      </select>
      <select id="selRes">
        <option value="1280x720">1280x720 @ 30fps</option>
        <option value="640x360">640x360 @ 30fps</option>
        <option value="1920x1080">1920x1080 @ 30fps</option>
      </select>
      <button id="btnPub" class="primary">Start Publish</button>
      <button id="btnStop" class="danger" disabled>Stop</button>
      <a id="linkWatch" href="/{app_html}/{stream_html}" target="_blank">Open Player →</a>
    </div>
  </div>
  <div class="stage"><video id="preview" autoplay muted playsinline></video></div>
  <div class="stats">
    <div class="stat"><div class="k">State</div><div class="v" id="stState">Idle</div></div>
    <div class="stat"><div class="k">Video Track</div><div class="v" id="stVideo">-</div></div>
    <div class="stat"><div class="k">Audio Track</div><div class="v" id="stAudio">-</div></div>
    <div class="stat"><div class="k">Frames / Packets</div><div class="v" id="stSent">0 / 0</div></div>
    <div class="stat"><div class="k">Out Bitrate</div><div class="v" id="stBitrate">0 kbps</div></div>
  </div>
  <div class="log" id="logBox"></div>
</div>
<script>
{WEBRTC_SIGNALING_JS}
const DEFAULT_APP = {app_json};
const DEFAULT_STREAM = {stream_json};

const preview = document.getElementById("preview");
const logBox = document.getElementById("logBox");
const inApp = document.getElementById("inApp");
const inStream = document.getElementById("inStream");
const inToken = document.getElementById("inToken");
const streamBadge = document.getElementById("streamBadge");
const linkWatch = document.getElementById("linkWatch");
const selSource = document.getElementById("selSource");

const initToken = new URLSearchParams(location.search).get("token");
if (initToken) inToken.value = initToken;

let pubCtx = null;
let fileCleanup = null;

function syncStreamLabels() {{
  const app = inApp.value.trim() || DEFAULT_APP;
  const stream = inStream.value.trim() || DEFAULT_STREAM;
  streamBadge.textContent = `${{app}}/${{stream}}`;
  linkWatch.href = buildPageHref(app, stream, "");
  document.title = `xiu WebRTC Publisher — ${{app}}/${{stream}}`;
}}
inApp.oninput = syncStreamLabels;
inStream.oninput = syncStreamLabels;
syncStreamLabels();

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
      await new Promise((r) => setTimeout(r, 300));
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

function applyVideoCodecPreference(transceiver, choice) {{
  if (typeof transceiver.setCodecPreferences !== "function") return;
  if (typeof RTCRtpSender === "undefined" || typeof RTCRtpSender.getCapabilities !== "function") return;
  const caps = RTCRtpSender.getCapabilities("video");
  if (!caps || !caps.codecs || !caps.codecs.length) return;

  const matchMime = (mime) => {{
    const m = (mime || "").toLowerCase();
    if (choice === "h264") return m === "video/h264";
    if (choice === "h265") return m === "video/h265" || m === "video/hevc";
    if (choice === "av1") return m === "video/av1";
    return false;
  }};

  const preferred = caps.codecs.filter((c) => matchMime(c.mimeType));
  if (!preferred.length) {{
    log(`WARN: Browser WebRTC sender does not advertise ${{choice.toUpperCase()}}; using default codec order.`);
    return;
  }}
  const rtx = caps.codecs.filter((c) => (c.mimeType || "").toLowerCase() === "video/rtx");
  const rest = caps.codecs.filter((c) => !matchMime(c.mimeType) && (c.mimeType || "").toLowerCase() !== "video/rtx");
  try {{
    transceiver.setCodecPreferences([...preferred, ...rtx, ...rest]);
    log(`Preferred video codec set to ${{choice.toUpperCase()}} (${{preferred.length}} profile(s))`);
  }} catch (e) {{
    log("WARN: setCodecPreferences failed: " + e.message);
  }}
}}

async function startPublish() {{
  await stopPublish();
  const PeerConnection = getPeerConnectionCtor();
  if (!PeerConnection) {{
    setStat("stState", "Unsupported");
    log(`ERROR: RTCPeerConnection is not available (typeof=${{typeof window.RTCPeerConnection}}, secureContext=${{window.isSecureContext}}). Check if a browser privacy/VPN extension is blocking WebRTC (try an Incognito window).`);
    return;
  }}

  const app = inApp.value.trim();
  const stream = inStream.value.trim();
  const token = inToken.value.trim();
  if (!app || !stream) {{
    log("ERROR: App and Stream names are required.");
    return;
  }}

  document.getElementById("btnPub").disabled = true;
  document.getElementById("btnStop").disabled = false;
  setStat("stState", "Acquiring Media...");

  const [wStr, hStr] = document.getElementById("selRes").value.split("x");
  const width = parseInt(wStr, 10), height = parseInt(hStr, 10);
  const fps = 30;
  const codecChoice = document.getElementById("selCodec").value;
  const sourceKind = selSource.value;

  let media = null;
  let pc = null;
  let statsIv = null;
  let teardownFn = null;

  try {{
    if (sourceKind === "file") {{
      const file = document.getElementById("fileInput").files[0];
      if (!file) throw new Error("Please choose a local video file first");
      const src = await openFileSource(file, document.getElementById("chkLoop").checked);
      fileCleanup = src.cleanup;
      media = src.media;
      src.video.onended = () => {{ log("Local file playback ended"); stopPublish(); }};
      const dur = Number.isFinite(src.video.duration) ? `${{src.video.duration.toFixed(1)}}s` : "unknown";
      log(`Local file: ${{file.name}} (${{src.srcW}}x${{src.srcH}}, ${{dur}}, audio=${{src.hasFileAudio ? "yes" : "no"}})`);
    }} else if (sourceKind === "screen") {{
      media = await navigator.mediaDevices.getDisplayMedia({{ video: {{ width, height, frameRate: fps }}, audio: true }});
    }} else {{
      media = await navigator.mediaDevices.getUserMedia({{ video: {{ width, height, frameRate: fps }}, audio: true }});
    }}
    preview.srcObject = media;

    setStat("stState", "Connecting...");
    pc = new PeerConnection({{
      bundlePolicy: "max-bundle",
      rtcpMuxPolicy: "require",
    }});

    const vTrack = media.getVideoTracks()[0];
    const aTrack = media.getAudioTracks()[0];
    if (vTrack) {{
      vTrack.onended = () => {{ log("Video source track ended"); stopPublish(); }};
      const vTrans = pc.addTransceiver(vTrack, {{
        direction: "sendonly",
        streams: [media],
        sendEncodings: [{{ maxBitrate: width >= 1920 ? 3_500_000 : 1_500_000, maxFramerate: fps }}],
      }});
      applyVideoCodecPreference(vTrans, codecChoice);
      setStat("stVideo", `${{codecChoice.toUpperCase()}} (${{width}}x${{height}})`);
    }} else {{
      setStat("stVideo", "none");
    }}

    if (aTrack) {{
      pc.addTransceiver(aTrack, {{ direction: "sendonly", streams: [media] }});
      setStat("stAudio", "opus");
    }} else {{
      setStat("stAudio", "none");
    }}

    const ctx = {{
      stopped: false,
      stop: async () => {{
        if (ctx.stopped) return;
        ctx.stopped = true;
        if (statsIv) {{ clearInterval(statsIv); statsIv = null; }}
        if (teardownFn) {{ const fn = teardownFn; teardownFn = null; await fn(); }}
        if (media) {{ for (const t of media.getTracks()) t.stop(); }}
        preview.srcObject = null;
        if (pc) {{ try {{ pc.close(); }} catch (_) {{}} }}
      }},
    }};
    pubCtx = ctx;

    pc.onconnectionstatechange = () => {{
      if (pubCtx !== ctx) return;
      const s = pc.connectionState;
      log("PeerConnection state: " + s);
      if (s === "connected") {{
        setStat("stState", "Publishing");
      }} else if (s === "failed" || s === "closed") {{
        setStat("stState", s === "failed" ? "Error" : "Stopped");
        stopPublish();
      }} else {{
        setStat("stState", s.charAt(0).toUpperCase() + s.slice(1));
      }}
    }};

    const sig = await exchangeSdp(pc, "whip", app, stream, token, log);
    if (ctx.stopped) {{
      await sig.teardown();
      return;
    }}
    teardownFn = sig.teardown;

    let prevBytes = 0;
    let prevTs = 0;
    statsIv = setInterval(async () => {{
      if (pubCtx !== ctx || pc.connectionState === "closed") return;
      try {{
        const report = await pc.getStats();
        let totalBytes = 0, framesEnc = 0, pktsSent = 0, nowTs = 0;
        report.forEach((s) => {{
          if (s.type === "outbound-rtp") {{
            totalBytes += s.bytesSent || 0;
            pktsSent += s.packetsSent || 0;
            if (s.timestamp > nowTs) nowTs = s.timestamp;
            const codec = s.codecId ? report.get(s.codecId) : null;
            if (s.kind === "video") {{
              framesEnc = s.framesEncoded || 0;
              const cname = codec ? formatCodecName(codec) : codecChoice.toUpperCase();
              const w = s.frameWidth || width;
              const h = s.frameHeight || height;
              const outFps = s.framesPerSecond !== undefined ? Math.round(s.framesPerSecond) : 0;
              setStat("stVideo", `${{cname}} (${{w}}x${{h}} @ ${{outFps}}fps)`);
            }} else if (s.kind === "audio" && codec) {{
              setStat("stAudio", formatCodecName(codec));
            }}
          }}
        }});
        if (prevTs > 0 && nowTs > prevTs) {{
          const kbps = Math.round(((totalBytes - prevBytes) * 8) / (nowTs - prevTs));
          setStat("stBitrate", Math.max(0, kbps) + " kbps");
        }}
        prevBytes = totalBytes;
        prevTs = nowTs;
        setStat("stSent", `${{framesEnc}} / ${{pktsSent}}`);
      }} catch (_) {{}}
    }}, 1000);
  }} catch (err) {{
    log("Publish failed: " + err.message);
    setStat("stState", "Error");
    if (media && !pubCtx) {{
      for (const t of media.getTracks()) t.stop();
      preview.srcObject = null;
    }}
    if (pc && !pubCtx) {{ try {{ pc.close(); }} catch (_) {{}} }}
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
window.addEventListener("beforeunload", () => {{ if (pubCtx) pubCtx.stop(); }});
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
    fn watch_and_publish_pages_embed_escaped_stream_and_whep_whip_pipelines() {
        let watch = render_watch_html("live", "cam_01");
        assert!(watch.contains("xiu WebRTC Player"));
        assert!(watch.contains("WHEP · RFC 9725"));
        assert!(watch.contains("exchangeSdp(pc, \"whep\""));
        assert!(watch.contains("application/trickle-ice-sdpfrag"));
        assert!(watch.contains("live/cam_01"));
        assert!(watch.contains("/live/cam_01/publish"));

        let publish = render_publish_html("live", "cam_01");
        assert!(publish.contains("xiu WebRTC Publisher"));
        assert!(publish.contains("WHIP · RFC 9725"));
        assert!(publish.contains("exchangeSdp(pc, \"whip\""));
        assert!(publish.contains("setCodecPreferences"));
        assert!(publish.contains("<option value=\"file\">"));
        assert!(publish.contains("captureStream()"));
        assert!(publish.contains("createMediaElementSource"));

        // Verify HTML & JS escaping against XSS characters
        let escaped = render_watch_html("a<b", "c\"d");
        assert!(!escaped.contains("a<b"));
        assert!(escaped.contains("a&lt;b"));
        assert!(escaped.contains("\\u003c"));
    }

    #[test]
    fn escape_markup_and_javascript_control_characters() {
        assert_eq!(super::escape_html("<&>'"), "&lt;&amp;&gt;&#39;");
        assert_eq!(
            super::escape_js_string("\\\n\r\t>&\u{2028}\u{2029}\u{0001}"),
            r#""\\\n\r\t\u003e\u0026\u2028\u2029\u0001""#,
        );
    }
}
