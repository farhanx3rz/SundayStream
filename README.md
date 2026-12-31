<div align="center">

# SundayStream

**Ultra-low-latency, zero-copy GPU WebRTC desktop streaming host for Windows — built in clean-room Rust.**

![Rust](https://img.shields.io/badge/Rust-2021_Edition-orange?logo=rust&logoColor=white)
![Platform](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-0078D6?logo=windows&logoColor=white)
![WebRTC](https://img.shields.io/badge/WebRTC-H.264_%7C_H.265_%7C_Opus-333333?logo=webrtc&logoColor=white)
![License](https://img.shields.io/badge/License-MIT_OR_Apache--2.0-green)
![Zero Copy](https://img.shields.io/badge/Pipeline-Zero--Copy_GPU-58a6ff)

<p>
  <img src="assets/demo.gif" alt="SundayStream Zero-Copy GPU Pipeline & Mock Telemetry Demo" width="900" />
</p>
<sub><em>Animated mock demo illustrating the zero-copy GPU pipeline, steady 60 FPS frame pacing, and bidirectional DataChannel input flow.</em></sub>

</div>

---

## Overview

**SundayStream** (`sunday_stream_host`) is a standalone, permissively licensed (`MIT OR Apache-2.0`) Windows remote desktop streaming engine written in **Rust**. It captures the desktop directly into GPU memory via **DXGI Desktop Duplication**, performs BT.709 color conversion on the GPU with **`ID3D11VideoProcessor`**, encodes **H.264 / H.265 (HEVC)** asynchronously using **Windows Media Foundation**, and streams video, **WASAPI Opus audio**, and bidirectional input over **WebRTC**.

Designed as a lightweight headless binary controlled via a simple **stdin/stdout NDJSON IPC protocol**, it drops cleanly into any backend, Electron/Tauri shell, or remote-access agent.

---

## Key Features & Engineering Highlights

- **Zero-Copy GPU Capture (`capture.rs`)** — Captures desktop frames directly as `ID3D11Texture2D` via DXGI Desktop Duplication with `AccumulatedFrames` draining and static-desktop GDI seeding.
- **GPU Color Conversion (`gpu_convert.rs`)** — Converts RGB desktop surfaces to `DXGI_FORMAT_NV12` (BT.709) on the GPU using `ID3D11VideoProcessor` backed by a 4-slot texture ring buffer.
- **Async Hardware Video Encoding (`encoder.rs`)** — Uses `IMFDXGIDeviceManager` + `MFCreateDXGISurfaceBuffer` for asynchronous hardware H.264 and H.265/HEVC encoding with live bitrate updates and an automatic **OpenH264** CPU fallback.
- **Low-Latency RTP & WebRTC (`rtp_packetizer.rs`, `session.rs`)** — Custom RFC 6184 (H.264 STAP-A/FU-A) and RFC 7798 (H.265 AP/FU) packetization over `TrackLocalStaticRTP`, `playout-delay: 0` RTP header extension, and a **1-slot latest-frame queue** to prevent multi-frame bufferbloat.
- **Adaptive Congestion Control & Fast ICE (`session.rs`)** — Monitors RTCP `ReceiverReport` RTT/loss and REMB with AIMD bitrate control, hysteresis resolution scaling (`2.5s` down / `6s` up), and fast ICE completion (`80 ms` after target `host`/`srflx` candidate, `600 ms` cap).
- **OS Timer & Power Hygiene (`main.rs`, `session.rs`)** — Configures `timeBeginPeriod(1)` and Windows 11 `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` for consistent frame pacing.
- **Full Remote Input & Focus Detection (`input.rs`, `focus.rs`)** — Injects mouse, keyboard, touch, and native **`PT_PEN` stylus** events via `CreateSyntheticPointerDevice`, plus a 40 ms debounced COM MTA **`IUIAutomation`** text-focus probe (`0x17`).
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

## Verified Benchmark (`1280×720 @ 60 FPS`, MS Edge WebRTC E2E)

| Metric | Value |
| :--- | :--- |
| **Time to First Frame (TTFF)** | `2030.1 ms` |
| **Decoded Frames (test window)** | `100` |
| **Dropped Frames** | **`0`** |
| **Capture Backend** | `dxgi` (zero-copy `ID3D11Texture2D`) |
| **Color Conversion** | `d3d11_video_processor` (4-slot NV12 ring) |
| **Video Encoder** | `h264_mf_hardware` (Media Foundation GPU MFT) |
| **ICE / Connection State** | `connected` / `connected` |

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
├── assets/demo.gif             # Pipeline & telemetry mock demo
└── .github/workflows/build.yml # Windows CI build workflow
```

---

## Quick Start & Build

### Prerequisites
- Windows 10 or Windows 11 (x64)
- Rust toolchain (`stable`, MSVC target)
- Hardware GPU with D3D11 / Media Foundation support (recommended; CPU OpenH264 fallback included)

### Build from Source

```powershell
cargo build --release
```

Output binary:

```text
target/release/sunday_stream_host.exe
```

### NDJSON Control Protocol

`sunday_stream_host.exe` reads newline-delimited JSON commands on `stdin` and writes JSON replies on `stdout`:

| Command | Purpose |
| :--- | :--- |
| `status` | Returns host version, detected GPUs/monitors, local IPs, and codec capabilities (`H264`, `H265`). |
| `offer` | Accepts a client WebRTC SDP offer + optional `stunServer` (`host`, `port`), returns SDP answer & `sessionId`. |
| `update` | Dynamically updates session parameters (bitrate, FPS, max resolution, cursor/input flags). |
| `close` | Gracefully tears down an active streaming session by `sessionId`. |
| `shutdown` | Closes all active sessions and exits cleanly. |

Example `status` request:

```json
{"id":1,"cmd":"status","payload":{}}
```

---

## Technical Skills & Keywords

`Rust` · `WebRTC` · `Real-Time Video Streaming` · `Zero-Copy GPU Pipeline` · `Direct3D 11` · `DXGI Desktop Duplication` · `Media Foundation` · `H.264` · `H.265 / HEVC` · `OpenH264` · `Opus` · `WASAPI` · `RTP (RFC 6184 / RFC 7798)` · `RTCP / AIMD Congestion Control` · `ICE / STUN / NAT Traversal` · `Async Systems (Tokio)` · `Win32 API` · `UI Automation` · `Low-Latency Systems Engineering` · `NDJSON IPC`

---

## License

Dual-licensed under **[MIT](LICENSE-MIT)** or **[Apache-2.0](LICENSE-APACHE)** at your option.

Built with Rust and permissive open-source crates (`webrtc`, `tokio`, `windows`, `openh264`, `opus1`, `serde`, `bytes`, `uuid`).
