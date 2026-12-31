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

### Live WebRTC Stream Capture (`1280×720 @ 60 FPS`)
Real decoded video stream captured from `sunday_stream_host.exe` into Microsoft Edge over WebRTC using [`bench/webrtc_e2e_bench.py`](bench/webrtc_e2e_bench.py):

<div align="center">
  <img src="assets/live-demo.gif" alt="SundayStream Live WebRTC Stream Capture in Microsoft Edge" width="860" />
</div>

### Pipeline Architecture Overview
Animated diagram of the 4-stage zero-copy GPU capture/encode path and DataChannel input flow:

<div align="center">
  <img src="assets/demo.gif" alt="SundayStream Pipeline Architecture Diagram" width="860" />
</div>

---

## Overview

**SundayStream** (`sunday_stream_host`) is a standalone, permissively licensed (`MIT OR Apache-2.0`) Windows remote desktop streaming engine written in **Rust**. It captures the desktop directly into GPU memory via **DXGI Desktop Duplication**, performs BT.709 color conversion on the GPU with **`ID3D11VideoProcessor`**, encodes **H.264 / H.265 (HEVC)** asynchronously using **Windows Media Foundation**, and streams video, **WASAPI Opus audio**, and bidirectional input over **WebRTC**.

Controlled via a simple **stdin/stdout NDJSON IPC protocol**, it runs as a self-contained headless binary behind any backend, desktop wrapper, or remote-access agent.

---

## Key Capabilities

- **Zero-Copy GPU Capture (`capture.rs`)** — Captures desktop frames directly as `ID3D11Texture2D` via DXGI Desktop Duplication with `AccumulatedFrames` draining and static-desktop GDI seeding.
- **GPU Color Conversion (`gpu_convert.rs`)** — Converts RGB desktop surfaces to `DXGI_FORMAT_NV12` (BT.709) on the GPU using `ID3D11VideoProcessor` backed by a 4-slot texture ring buffer.
- **Async Hardware Video Encoding (`encoder.rs`)** — Uses `IMFDXGIDeviceManager` + `MFCreateDXGISurfaceBuffer` for asynchronous hardware H.264 and H.265/HEVC encoding with live bitrate updates and an automatic **OpenH264** CPU fallback (including live `ENCODER_OPTION_BITRATE` / `ENCODER_OPTION_MAX_BITRATE` adaptation).
- **Corruption-Free Low-Latency RTP (`rtp_packetizer.rs`, `session.rs`)** — Custom RFC 6184 (H.264 STAP-A/FU-A) and RFC 7798 (H.265 AP/FU) packetization over `TrackLocalStaticRTP`, `playout-delay: 0` RTP header extension, and a 1-slot frame queue that preserves queued keyframes and requests an IDR whenever an unsent P-frame is dropped.
- **Adaptive Congestion Control & Fast ICE (`session.rs`)** — Monitors RTCP `ReceiverReport` RTT/loss and REMB with AIMD bitrate control, hysteresis resolution scaling (`2.5s` down / `6s` up), and fast ICE completion (`80 ms` after target `host`/`srflx` candidate, `600 ms` cap).
- **OS Timer & Power Hygiene (`main.rs`, `session.rs`)** — Configures `timeBeginPeriod(1)` and Windows 11 `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` for consistent frame pacing.
- **Remote Input & Focus Detection (`input.rs`, `focus.rs`)** — Injects mouse, keyboard, touch, and native **`PT_PEN` stylus** events via `CreateSyntheticPointerDevice`, plus a 40 ms debounced COM MTA **`IUIAutomation`** text-focus probe (`0x17`).
- **Resilient System Audio (`audio.rs`)** — Captures system audio via **WASAPI loopback**, encodes with **Opus (`48 kHz`)**, and auto-recovers on `AUDCLNT_E_DEVICE_INVALIDATED`.

---

## Architecture

```mermaid
flowchart LR
    A["Windows Desktop"] --> B["DXGI Capture<br/>(ID3D11Texture2D)"]
    B --> C["D3D11VideoProcessor<br/>(RGB -> NV12 Ring)"]
    C --> D["Media Foundation<br/>(Async H.264 / H.265)"]
    D --> E["RTP Packetizer<br/>(RFC 6184 / 7798)"]
    E --> F["WebRTC Session<br/>(playout-delay: 0)"]
    G["WASAPI Loopback"] --> H["Opus 48 kHz"] --> F
    F <--> I["Remote Client<br/>(Browser / Mobile)"]
    I --> J["DataChannel<br/>(Mouse / Key / PT_PEN)"] --> K["Win32 Input Injection"]
    L["UIA TextFocusProbe"] --> F
```

---

## Reproducible Sustained Benchmark

Measured over a **10.01-second** sustained `1280×720 @ 60 FPS` session streaming a live fullscreen 60 FPS motion target into Microsoft Edge via [`bench/webrtc_e2e_bench.py`](bench/webrtc_e2e_bench.py):

| Metric | Measured Result |
| :--- | :--- |
| **Measurement Window** | `10.01 s` |
| **Resolution / Target FPS** | `1280×720 @ 60 FPS` |
| **Time to First Frame (cold Edge + DTLS)** | `8966.6 ms` |
| **Decoded Frames (10s window)** | `591` |
| **Dropped Frames** | `1` |
| **Sustained Client FPS** | `59.0 FPS` |
| **Host Frames Encoded** | `595` |
| **Avg Host Encode Time** | `4.74 ms / frame` |
| **Avg Stream Bitrate** | `29.57 Mbps` |
| **Avg RTP Jitter** | `1.0 ms` |
| **Frame Queue Drops (`slabDrops`)** | `0` |
| **Capture / Color / Encoder** | `dxgi` / `d3d11_video_processor` / `h264_mf_hardware` |

### Reproduce Locally

```powershell
# 1. Run Rust unit tests (17 tests)
cargo test

# 2. Build release binary
cargo build --release

# 3. Run 10-second WebRTC E2E benchmark in Microsoft Edge (requires Playwright + Pillow)
python bench/webrtc_e2e_bench.py --duration 10 --fps 60 --width 1280 --height 720 --motion-window
```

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
│   ├── input.rs                # Mouse, keyboard, touch & PT_PEN synthetic stylus injection
│   └── focus.rs                # Debounced UIAutomation text-focus probe
├── bench/
│   └── webrtc_e2e_bench.py     # Reproducible Edge WebRTC E2E benchmark & GIF recorder
├── assets/
│   ├── live-demo.gif           # Real WebRTC stream recording
│   └── demo.gif                # Pipeline architecture diagram
└── .github/workflows/build.yml # Windows CI test & release build workflow
```

---

## NDJSON Control Protocol

`sunday_stream_host.exe` reads newline-delimited JSON requests (`{"id": <any>, "cmd": "<name>", "payload": {...}}`) on `stdin` and writes JSON replies (`{"id": <any>, "ok": true|false, "status": <u16>, "data": {...}}`) on `stdout`.

| Command | Payload Fields | Purpose |
| :--- | :--- | :--- |
| `status` | `{}` | Returns host version, monitors (`displays`), `hostIps`, `hevcSupported`, `codecs`, and active `sessions`. |
| `control_state` | `method` (`"GET"` \| `"POST"`) | Queries active session state (`"GET"`), or closes all active sessions (`"POST"`). |
| `offer` | `sdp`, optional `sessionId`/`sessionID`, `displayId`/`displayID`, `fps` (`30\|60\|90\|120`), `maxBitrateMbps`, `maxWidth`, `maxHeight`, `maxSize`, `audio`, `showCursor`, `allowInput`, `codec`, `preferredCodec`, `stunServer` (`{host, port}`) | Creates a new WebRTC session (or renegotiates if `sessionId` is provided) and returns `{sessionId, sessionID, type: "answer", sdp, displayID, diagnostics}`. |
| `session_diag` | `sessionId` / `sessionID` | Returns live `SessionDiag` metrics (`framesEncoded`, `bweTargetBps`, `rttMs`, `lossRate`, `slabDrops`, `encoder`, `capture`, `colorConvert`, `totalEncodeTime`). |
| `session_update` | `sessionId`/`sessionID`, optional `displayId`/`displayID`, `fps`, `updateBitrate`, `maxBitrateMbps`, `showCursor`, `allowInput`, `updateMaxSize`, `maxWidth`, `maxHeight`, `maxSize` | Live-updates stream FPS, bitrate ceiling, cursor/input flags, capture size cap, or active monitor. |
| `session_close` | `sessionId` / `sessionID` | Tears down an active session and joins its video thread. |
| `shutdown` | `{}` | Closes all active sessions and exits cleanly. |

Example `status` and `session_close` requests:

```json
{"id":1,"cmd":"status","payload":{}}
{"id":2,"cmd":"session_close","payload":{"sessionId":"550e8400-e29b-41d4-a716-446655440000"}}
```

---

## Build from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- Rust toolchain (`stable`, MSVC target)
- Hardware GPU with D3D11 / Media Foundation support (recommended; CPU OpenH264 fallback included)

```powershell
cargo build --release
# Output: target/release/sunday_stream_host.exe
```

---

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)** at your option.

Built with Rust and permissive open-source crates (`webrtc`, `tokio`, `windows`, `openh264`, `opus1`, `serde`, `bytes`, `uuid`).
