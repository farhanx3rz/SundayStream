<div align="center">

# SundayStream

**Low-latency, zero-copy GPU WebRTC desktop streaming host for Windows — built in clean-room Rust.**

![Rust](https://img.shields.io/badge/Rust-2021_Edition-orange?logo=rust&logoColor=white)
![Platform](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-0078D6?logo=windows&logoColor=white)
![WebRTC](https://img.shields.io/badge/WebRTC-H.264_%7C_H.265_%7C_Opus-333333?logo=webrtc&logoColor=white)
![License](https://img.shields.io/badge/License-MIT_OR_Apache--2.0-green)

</div>

---

## Demos

> **Harness Note:** Both demos below were recorded with [`bench/record_demos.py`](bench/record_demos.py) using a standalone Edge WebRTC client on a single Windows machine over **same-machine loopback** (not from an external app UI or two-machine network).

### Remote Control (Host Desktop vs. WebRTC Client)
Real side-by-side recording of remote click, keyboard typing, and window drag sent over the WebRTC `"input"` DataChannel and injected via Win32 `SendInput` ([`bench/results/remote_control_demo.json`](bench/results/remote_control_demo.json)):

<div align="center">
  <img src="assets/demo.gif?v=p4" alt="SundayStream Real Remote Control Side-by-Side (Host Desktop vs WebRTC Client)" width="860" />
</div>

### Standalone Harness Connect & Stream (`1280×720 @ 60 FPS`, `15 Mbps` Cap)
Real recording from clicking **Start WebRTC Stream** in the standalone benchmark client through WebRTC negotiation into live moving `1280×720 @ 60 FPS` H.264 video, with all HUD metrics sampled from `getStats()` and `session_diag` ([`bench/results/live_demo_stream.json`](bench/results/live_demo_stream.json)):

<div align="center">
  <img src="assets/live-demo.gif?v=p4" alt="SundayStream Standalone Harness Connect and 1280x720 60 FPS WebRTC Stream" width="860" />
</div>

---

## Overview

**SundayStream** (`sunday_stream_host`) is a standalone, permissively licensed (`MIT OR Apache-2.0`) Windows remote desktop streaming engine written in **Rust**. It captures the desktop directly into GPU memory via **DXGI Desktop Duplication**, performs BT.709 color conversion on the GPU with **`ID3D11VideoProcessor`**, encodes **H.264 / H.265 (HEVC)** asynchronously using **Windows Media Foundation**, and streams video, **WASAPI Opus audio**, and bidirectional input over **WebRTC**.

Controlled via a **stdin/stdout NDJSON IPC protocol**, it runs as a headless binary behind an authenticated backend or desktop/mobile wrapper.

---

## Key Capabilities

- **Zero-Copy GPU Capture (`capture.rs`)** — Captures desktop frames directly as `ID3D11Texture2D` via DXGI Desktop Duplication with `AccumulatedFrames` draining and GDI fallback/seeding.
- **GPU Color Conversion (`gpu_convert.rs`)** — Converts RGB desktop surfaces to `DXGI_FORMAT_NV12` (BT.709) on the GPU using `ID3D11VideoProcessor` backed by a 4-slot texture ring buffer.
- **Async Hardware Video Encoding (`encoder.rs`)** — Uses `IMFDXGIDeviceManager` + `MFCreateDXGISurfaceBuffer` for asynchronous hardware H.264 and H.265/HEVC encoding with `ICodecAPI` rate-control (CBR on AMD, PeakConstrainedVBR on NVIDIA/Intel), live bitrate updates, and an automatic **OpenH264** CPU fallback.
- **Low-Latency RTP & Frame Slot (`rtp_packetizer.rs`, `session.rs`)** — Custom RFC 6184 (H.264 STAP-A/FU-A) and RFC 7798 (H.265 AP/FU) packetization over `TrackLocalStaticRTP`, adaptive `playout-delay` RTP header extension (`0/0` on `<= 5 ms` RTT & `< 1%` loss, stepping up to `0/2`, `1/8`, `2/15` as RTT/loss increase), and a 1-slot frame queue that preserves queued keyframes and requests an IDR whenever an unsent P-frame is dropped.
- **Adaptive Congestion Control & Fast ICE (`session.rs`)** — Monitors RTCP `ReceiverReport` RTT/loss and REMB with AIMD bitrate control, hysteresis resolution scaling (`2.5s` down / `6s` up), mDNS `.local` disabled on `SettingEngine` to avoid resolution stalls, trickle ICE (`ice_candidate`), and configurable STUN/TURN `iceServers`.
- **OS Timer & Power Hygiene (`main.rs`, `session.rs`)** — Configures `timeBeginPeriod(1)` and Windows 11 `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` for consistent frame pacing.
- **Remote Input & Focus Detection (`input.rs`, `focus.rs`)** — Injects mouse, keyboard (scancode + Unicode), and native **`PT_PEN` stylus** events via `CreateSyntheticPointerDevice` (with mouse fallback), plus a 40 ms debounced COM MTA **`IUIAutomation`** text-focus probe (`0x17`).
- **Resilient System Audio (`audio.rs`)** — Captures system audio via **WASAPI loopback**, encodes with **Opus (`48 kHz` stereo)**, propagates `AUDCLNT_E_DEVICE_INVALIDATED` / `AUDCLNT_E_SERVICE_NOT_RUNNING` errors for automatic restart, and reopens automatically when the Windows default render device changes.

---

## Architecture

```mermaid
flowchart LR
    A["Windows Desktop"] --> B["DXGI Capture<br/>(ID3D11Texture2D)"]
    B --> C["D3D11VideoProcessor<br/>(RGB -> NV12 Ring)"]
    C --> D["Media Foundation<br/>(Async H.264 / H.265)"]
    D --> E["RTP Packetizer<br/>(RFC 6184 / 7798)"]
    E --> F["WebRTC Session<br/>(Adaptive playout-delay)"]
    G["WASAPI Loopback"] --> H["Opus 48 kHz"] --> F
    F <--> I["Remote Client<br/>(Browser / Mobile)"]
    I --> J["DataChannel<br/>(Mouse / Keyboard / PT_PEN)"] --> K["Win32 Input Injection"]
    L["UIA TextFocusProbe"] --> F
```

---

## Reproducible Benchmarks

> **Single-Machine Loopback Caveat:** All measurements below were collected on **one Windows machine talking to itself (same-machine loopback)** at commit `18521fb` on `AMD Radeon RX 9060 XT` / `Windows-11-10.0.26300-SP0`. Even the STUN run only measures local STUN candidate-gathering overhead while both peers remain on the same machine; it does **not** measure two-machine internet latency, NAT traversal, or TURN relay performance.
>
> **Metric Scope:** `Avg Host Encode Time` measures GPU encode duration only and `Avg Network RTT` measures WebRTC transport round-trip time on loopback only; neither is total input-to-display latency.

### Sustained Stream (`1280×720 @ 60 FPS`, `15 Mbps` Cap — [`bench/results/live_demo_stream.json`](bench/results/live_demo_stream.json))

| Metric | Measured Result |
| :--- | :--- |
| **Sustained Measurement Window** | `10.24 s` |
| **Resolution / Target FPS / Bitrate Cap** | `1280×720 @ 60 FPS` (`15 Mbps` cap) |
| **Cold-Edge Time to First Frame (single session)** | `934.4 ms` |
| **Decoded Frames / Dropped Frames (10.24 s)** | `604` / `0` |
| **Sustained Client FPS** | `59.0 FPS` |
| **Host Frames Encoded** | `846` |
| **Avg Host Encode Time** | `4.49 ms / frame` |
| **Avg Stream Bitrate** | `14.82 Mbps` |
| **Avg RTP Jitter** | `0.3 ms` |
| **Avg Network RTT (same-machine loopback)** | `0.0 ms` |
| **Selected Candidate Pair** | `host/host` |
| **Frame Queue Drops (`slabDrops`)** | `0` |
| **Host CPU (`sunday_stream_host.exe`)** | `10.8%` of 1 core (`0.9%` of 12-core system) |
| **Host Memory (`Working Set` / `Private Bytes`)** | `91.1 MB` avg (`92.6 MB` peak) / `88.0 MB` avg (`89.6 MB` peak) |
| **Capture / Color / Encoder / Codec** | `dxgi` / `d3d11_video_processor` / `h264_mf_hardware` / `video/H264` |

### Connection Time (10-Run Same-Machine Loopback, [`bench/connect_bench.py`](bench/connect_bench.py))

| Path (Same Machine) | Answer Created (Median) | ICE + DTLS Connected (Median) | First Frame Shown (Median / P95) | Saved Results |
| :--- | :--- | :--- | :--- | :--- |
| **Same-Machine Loopback (No STUN)** | `43.0 ms` | `48.4 ms` | `228.9 ms` / `991.5 ms` | [`connect_bench_loopback.json`](bench/results/connect_bench_loopback.json) |
| **Same-Machine Loopback + STUN Gathering (`stun.l.google.com:19302`)** | `163.0 ms` | `174.9 ms` | `365.4 ms` / `1537.4 ms` | [`connect_bench_stun_loopback.json`](bench/results/connect_bench_stun_loopback.json) |

### Not Measured / Missing Evidence

The following have **not** been benchmarked in this repository yet:
- **End-to-end input-to-display latency** (glass-to-glass timing from synthetic input event to rendered remote frame update).
- **Two-machine LAN, real internet, NAT traversal, and TURN relay benchmarks** (all current runs are single-machine loopback).
- **Network impairment simulation** (packet loss, jitter, added RTT, and bandwidth-cap shaping); AIMD/BWE congestion control is currently verified by unit tests only.

### Reproduce Locally

```powershell
# 1. Run Rust unit & IPC integration tests
cargo test

# 2. Build release binary
cargo build --release

# 3. Run 10-second WebRTC E2E benchmark in Microsoft Edge (requires Playwright + Pillow)
python bench/webrtc_e2e_bench.py --duration 10 --fps 60 --width 1280 --height 720 --bitrate-mbps 15 --motion-window

# 4. Run 10-run connection-time benchmarks and save JSON results
python bench/connect_bench.py --runs 10 --out bench/results/connect_bench_loopback.json
python bench/connect_bench.py --runs 10 --stun stun.l.google.com:19302 --out bench/results/connect_bench_stun_loopback.json

# 5. Re-record both demo GIFs and save raw JSON results
python bench/record_demos.py
```

---

## Security & Known Limitations

- **IPC Trust Boundary (Important):** `SUNDAY_STREAM_AUTH_TOKEN` **only** authenticates the local `stdin`/`stdout` NDJSON pipe between the parent controller process and `sunday_stream_host.exe`. It provides no internet-facing authentication, authorization, or transport security on its own; internet access control (user authentication, device ownership checks, scope enforcement, offline lock, TLS, and API rate limiting) depends entirely on the external backend/control plane (e.g., Sunday's backend, which lives outside this repository).
- **Fail-closed IPC authentication (`auth.rs`, `main.rs`):** Set `SUNDAY_STREAM_AUTH_TOKEN` (minimum 16 characters) in the host environment and pass `"authToken"` on every NDJSON request. Without `SUNDAY_STREAM_AUTH_TOKEN` (unless `SUNDAY_STREAM_ALLOW_UNAUTHENTICATED=1` is explicitly set for local dev), `status` reports `authRequired: true` with redacted `displays`, `hostIps`, and `sessions`, and all privileged commands (`offer`, `ice_candidate`, `session_diag`, `session_update`, `session_close`, `control_state`, `shutdown`) fail closed with `401`. Verification uses constant-time comparison with a 5-failure / 30-second lockout (`429`).
- **Least-privilege remote input (`main.rs`, `input.rs`):** `offer` defaults `allowInput` to `false` (view-only unless explicitly enabled), binary input packets are capped at 1024 bytes (`256` bytes for Unicode text) and rate-limited (`1000/s` steady, `200` burst) — with release events (`mouse-up`, `key-up`, `pen-up`) for currently held inputs bypassing the rate limiter so held keys or buttons cannot stick — and held keys, mouse buttons, and `PT_PEN` contacts are released on disconnect or revocation.
- **Bounded signaling (`main.rs`, `protocol.rs`):** NDJSON lines are capped at `256 KiB` (`413`) and SDP offers are validated and capped at `128 KiB`.
- **TURN support status:** The host accepts configurable STUN and TURN `iceServers` (`urls`, `username`, `credential`), verified by unit tests, but no TURN server is bundled and live TURN relay traversal has not yet been benchmarked against a deployed TURN server.
- **No native multi-touch (`PT_TOUCH`) handler:** `src/input.rs` implements mouse, keyboard, and `PT_PEN` stylus injection; native multi-touch injection is not yet implemented.

---

## Project Structure

```text
SundayStream/
├── Cargo.toml                  # Crate manifest (MIT OR Apache-2.0)
├── src/
│   ├── main.rs                 # NDJSON stdin/stdout control loop & session lifecycle
│   ├── protocol.rs             # Typed IPC request/response schemas & config parsers
│   ├── display.rs              # Monitor enumeration, GPU info, local IP discovery
│   ├── capture.rs              # Zero-copy DXGI Desktop Duplication capturer
│   ├── gpu_convert.rs          # D3D11VideoProcessor RGB -> NV12 BT.709 converter
│   ├── encoder.rs              # Async Media Foundation H.264/H.265 + OpenH264 fallback
│   ├── rtp_packetizer.rs       # RFC 6184 (H.264) & RFC 7798 (H.265) RTP packetizer
│   ├── session.rs              # WebRTC PeerConnection, BWE/AIMD, 1-slot frame pipeline
│   ├── audio.rs                # WASAPI loopback capture & Opus encoding w/ recovery
│   ├── input.rs                # Mouse, keyboard & PT_PEN synthetic stylus injection
│   └── focus.rs                # Debounced UIAutomation text-focus probe
├── bench/
│   ├── webrtc_e2e_bench.py     # Reproducible Edge WebRTC sustained E2E benchmark
│   ├── connect_bench.py        # 10-run correlated connection-time benchmark
│   ├── record_demos.py         # Real-session GIF & JSON recorder
│   └── results/                # Raw benchmark & demo recording JSON outputs
├── assets/
│   ├── demo.gif                # Real side-by-side remote control recording
│   └── live-demo.gif           # Real Live View connect & stream recording
└── .github/workflows/build.yml # Windows CI test & release build workflow
```

---

## NDJSON Control Protocol

`sunday_stream_host.exe` reads newline-delimited JSON requests (`{"id": <any>, "cmd": "<name>", "authToken": "<token>", "payload": {...}}`) on `stdin` (256 KiB max line) and writes JSON replies (`{"id": <any>, "ok": true|false, "status": <u16>, "data": {...}}`) on `stdout`.

| Command | Payload Fields | Purpose |
| :--- | :--- | :--- |
| `status` | `{}` | Returns host version, `processReadyAtMs`, `authRequired`, and (when authenticated) monitors (`displays`), `hostIps`, `hevcSupported`, `codecs`, and active `sessions`. |
| `control_state` | `method` (`"GET"` \| `"POST"`) | Queries active session state (`"GET"`), or closes all active sessions (`"POST"`). |
| `offer` | `sdp`, optional `sessionId`/`sessionID`, `displayId`/`displayID`, `fps` (`30\|60\|90\|120`), `maxBitrateMbps`, `maxWidth`, `maxHeight`, `maxSize`, `audio`, `showCursor`, `allowInput`, `codec`, `preferredCodec`, `stunServer` (`{host, port}`), `iceServers` (`[{urls, username, credential}]`) | Creates a new WebRTC session (or renegotiates if `sessionId` is provided) and returns `{sessionId, sessionID, type: "answer", sdp, displayID, diagnostics}`. |
| `ice_candidate` | `sessionId`/`sessionID`, `candidate`, optional `sdpMid`, `sdpMLineIndex` | Adds a trickled remote ICE candidate (ignores empty and `.local` mDNS candidates). |
| `session_diag` | `sessionId` / `sessionID` | Returns live `SessionDiag` metrics (`framesEncoded`, `timings`, `bweTargetBps`, `rttMs`, `lossRate`, `slabDrops`, `encoder`, `capture`, `colorConvert`, `totalEncodeTime`). |
| `session_update` | `sessionId`/`sessionID`, optional `displayId`/`displayID`, `fps`, `updateBitrate`, `maxBitrateMbps`, `showCursor`, `allowInput`, `updateMaxSize`, `maxWidth`, `maxHeight`, `maxSize` | Live-updates stream FPS, bitrate ceiling, cursor/input flags, capture size cap, or active monitor. |
| `session_close` | `sessionId` / `sessionID` | Tears down an active session and joins its video thread. |
| `shutdown` | `{}` | Closes all active sessions and exits cleanly. |

Example `status` and `session_close` requests (include `"authToken"` matching `SUNDAY_STREAM_AUTH_TOKEN`; omitting it causes `status` to return redacted metadata and `session_close` and all other privileged commands to fail closed with `401`):

```json
{"id":1,"cmd":"status","authToken":"<SUNDAY_STREAM_AUTH_TOKEN>","payload":{}}
{"id":2,"cmd":"session_close","authToken":"<SUNDAY_STREAM_AUTH_TOKEN>","payload":{"sessionId":"550e8400-e29b-41d4-a716-446655440000"}}
```

---

## Build from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- Rust toolchain (`stable`, MSVC target) with `rustfmt` and `clippy`
- Hardware GPU with D3D11 / Media Foundation support (recommended; CPU OpenH264 fallback included)

```powershell
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
# Output: target/release/sunday_stream_host.exe
```

---

## Configuration

| Environment Variable | Default | Purpose |
| :--- | :--- | :--- |
| `SUNDAY_STREAM_AUTH_TOKEN` | *(required)* | Shared secret (`>= 16` chars) required via `"authToken"` on every privileged NDJSON request. |
| `SUNDAY_STREAM_ALLOW_UNAUTHENTICATED` | `false` | Set to `1` or `true` only for isolated local development when running without `SUNDAY_STREAM_AUTH_TOKEN`. |

---

## Remote Access & STUN/TURN Setup

- **Built into SundayStream:** WebRTC ICE/DTLS/SRTP transport, configurable `iceServers` (STUN + TURN UDP/TCP/TLS) and legacy `stunServer` on `offer`, trickle ICE (`ice_candidate`), and mDNS `.local` filtering.
- **Provided by your control plane (e.g., Sunday):** Signaling relay over an authenticated channel, user/device pairing, and a TURN server (such as `coturn`) for symmetric NAT / CGNAT traversal. Without a deployed TURN server, worldwide connectivity across strict NATs is not guaranteed.

---

## Diagnostics & Troubleshooting

- Query `status` for `authRequired`, `uptimeMs`, `processReadyAtMs`, `displays`, `hostIps`, `codecs`, and active `sessions`.
- Query `session_diag` for `timings` (`offerReceivedMs`, `answerCreatedMs`, `iceConnectedMs`, `dtlsConnectedMs`, `firstFrameEncodedMs`, `firstRtpSentMs`), `bweTargetBps`, `rttMs`, `lossRate`, `slabDrops`, `audioRestarts`, `inputEventsAccepted`, `inputEventsRejected`, `disconnectedForMs`, `encoder`, `capture`, and `colorConvert`.
- `ICodecAPI::SetValue` results and WASAPI audio recovery events are logged to `stderr` so `stdout` remains clean NDJSON.

---

## Hardware Compatibility

| Component | Verified in This Repo | Notes |
| :--- | :--- | :--- |
| **AMD Radeon RX 9060 XT (Windows 11)** | Yes (`h264_mf_hardware`, `dxgi`, `d3d11_video_processor`) | CBR mode (`0`) with `ICodecAPI` applied pre-`SetOutputType` |
| **NVIDIA / Intel Hardware MFT** | Not benchmarked here | Configured with PeakConstrainedVBR (`1`); requires hardware verification |
| **OpenH264 CPU Fallback** | Yes (`cargo test` unit suite) | Automatic fallback when hardware MFT is unavailable |

---

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)** at your option.

Built with Rust and permissive open-source crates (`webrtc`, `tokio`, `windows`, `openh264`, `opus1`, `serde`, `bytes`, `uuid`).
