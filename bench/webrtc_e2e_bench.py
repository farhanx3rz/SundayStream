#!/usr/bin/env python3
"""Standalone reproducible WebRTC end-to-end benchmark & live demo recorder for SundayStream.

Drives target/release/sunday_stream_host.exe directly over stdin/stdout NDJSON and connects
Microsoft Edge over WebRTC to measure TTFF, sustained FPS, dropped frames, bitrate, jitter,
and host-side encode metrics.

Usage:
  python bench/webrtc_e2e_bench.py --duration 10 --fps 60 --width 1280 --height 720 --motion-window
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import ctypes
import http.server
import io
import json
import os
import secrets
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

EDGE_CANDIDATES = [
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
]


def find_edge() -> str:
    for path in EDGE_CANDIDATES:
        if os.path.exists(path):
            return path
    found = shutil.which("msedge")
    if found:
        return found
    raise FileNotFoundError("Microsoft Edge (msedge.exe) not found")


class _FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", ctypes.c_uint32), ("dwHighDateTime", ctypes.c_uint32)]


class _PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", ctypes.c_uint32),
        ("PageFaultCount", ctypes.c_uint32),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


class ProcessResourceSampler:
    """Samples Win32 process CPU time and Working Set / Private Bytes for a PID."""

    def __init__(self, pid: int):
        self.pid = pid
        self.logical_cores = os.cpu_count() or 1
        self._kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        self._psapi = ctypes.WinDLL("psapi", use_last_error=True)
        self._t0_cpu: float | None = None
        self._t0_wall: float | None = None
        self._ws_mb_samples: list[float] = []
        self._priv_mb_samples: list[float] = []

    def _read_once(self) -> tuple[float, float, float] | None:
        handle = self._kernel32.OpenProcess(0x1000, False, int(self.pid))
        if not handle:
            return None
        try:
            ft_create, ft_exit, ft_kern, ft_user = _FILETIME(), _FILETIME(), _FILETIME(), _FILETIME()
            if not self._kernel32.GetProcessTimes(
                handle,
                ctypes.byref(ft_create),
                ctypes.byref(ft_exit),
                ctypes.byref(ft_kern),
                ctypes.byref(ft_user),
            ):
                return None
            kern_s = ((ft_kern.dwHighDateTime << 32) | ft_kern.dwLowDateTime) * 1e-7
            user_s = ((ft_user.dwHighDateTime << 32) | ft_user.dwLowDateTime) * 1e-7

            pmc = _PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ctypes.sizeof(pmc)
            if not self._psapi.GetProcessMemoryInfo(handle, ctypes.byref(pmc), pmc.cb):
                return None
            ws_mb = pmc.WorkingSetSize / (1024.0 * 1024.0)
            priv_mb = pmc.PrivateUsage / (1024.0 * 1024.0)
            return kern_s + user_s, ws_mb, priv_mb
        finally:
            self._kernel32.CloseHandle(handle)

    def start(self) -> None:
        sample = self._read_once()
        if sample is not None:
            cpu_s, ws_mb, priv_mb = sample
            self._t0_cpu = cpu_s
            self._t0_wall = time.perf_counter()
            self._ws_mb_samples.append(ws_mb)
            self._priv_mb_samples.append(priv_mb)

    def sample(self) -> None:
        sample = self._read_once()
        if sample is not None:
            _, ws_mb, priv_mb = sample
            self._ws_mb_samples.append(ws_mb)
            self._priv_mb_samples.append(priv_mb)

    def finish(self) -> dict[str, Any] | None:
        sample = self._read_once()
        if sample is None or self._t0_cpu is None or self._t0_wall is None:
            return None
        cpu_s, ws_mb, priv_mb = sample
        self._ws_mb_samples.append(ws_mb)
        self._priv_mb_samples.append(priv_mb)
        wall_s = max(time.perf_counter() - self._t0_wall, 1e-6)
        cpu_delta = max(0.0, cpu_s - self._t0_cpu)
        return {
            "logicalCores": self.logical_cores,
            "hostCpuPercentOfOneCore": round((cpu_delta / wall_s) * 100.0, 1),
            "hostCpuPercentOfSystem": round((cpu_delta / (wall_s * self.logical_cores)) * 100.0, 1),
            "hostWorkingSetAvgMb": round(sum(self._ws_mb_samples) / len(self._ws_mb_samples), 1),
            "hostWorkingSetPeakMb": round(max(self._ws_mb_samples), 1),
            "hostPrivateBytesAvgMb": round(sum(self._priv_mb_samples) / len(self._priv_mb_samples), 1),
            "hostPrivateBytesPeakMb": round(max(self._priv_mb_samples), 1),
        }


RECEIVER_HTML = """<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <title>SundayStream WebRTC Receiver</title>
  <style>
    html, body { margin: 0; padding: 0; background: #0d1117; overflow: hidden; }
    video { width: 100vw; height: 100vh; object-fit: contain; background: #000; }
  </style>
</head>
<body>
  <video id="screen" autoplay muted playsinline></video>
  <script>
    const video = document.getElementById('screen');
    let pc = null;
    let sessionId = null;

    async function start() {
      pc = new RTCPeerConnection({ iceServers: [] });
      pc.addTransceiver('video', { direction: 'recvonly' });
      const dc = pc.createDataChannel('input');
      dc.onopen = () => {};
      pc.ontrack = (ev) => {
        if (ev.track.kind === 'video') {
          video.srcObject = ev.streams[0] || new MediaStream([ev.track]);
          video.play().catch(() => {});
        }
      };

      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      await new Promise((resolve) => {
        if (pc.iceGatheringState === 'complete') return resolve();
        const timer = setTimeout(resolve, 600);
        pc.onicegatheringstatechange = () => {
          if (pc.iceGatheringState === 'complete') {
            clearTimeout(timer);
            resolve();
          }
        };
      });

      const resp = await fetch('/api/offer', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ sdp: pc.localDescription.sdp, type: 'offer' }),
      });
      const ans = await resp.json();
      if (!resp.ok) throw new Error(ans.error || 'offer failed');
      sessionId = ans.sessionId || ans.sessionID;
      await pc.setRemoteDescription({ type: 'answer', sdp: ans.sdp });
    }

    window.__benchStats = async () => {
      const q = video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null;
      let rtp = null;
      if (pc) {
        const stats = await pc.getStats();
        const codecs = {};
        stats.forEach((r) => {
          if (r.type === 'codec') codecs[r.id] = r.mimeType;
        });
        stats.forEach((r) => {
          if (r.type === 'inbound-rtp' && r.kind === 'video') {
            rtp = {
              framesDecoded: r.framesDecoded || 0,
              framesDropped: r.framesDropped || 0,
              framesPerSecond: r.framesPerSecond || 0,
              bytesReceived: r.bytesReceived || 0,
              jitterMs: (r.jitter || 0) * 1000.0,
              codec: codecs[r.codecId] || '',
            };
          }
        });
      }
      return {
        sessionId,
        w: video.videoWidth || 0,
        h: video.videoHeight || 0,
        rs: video.readyState || 0,
        conn: pc ? pc.connectionState : 'none',
        ice: pc ? pc.iceConnectionState : 'none',
        totalVideoFrames: q ? q.totalVideoFrames : 0,
        droppedVideoFrames: q ? q.droppedVideoFrames : 0,
        rtp,
      };
    };

    const hudCanvas = document.createElement('canvas');
    hudCanvas.width = 860;
    hudCanvas.height = 484;
    const hudCtx = hudCanvas.getContext('2d');

    window.__captureFrame = (hudLine) => {
      if (!video.videoWidth || !video.videoHeight) return null;
      const cw = hudCanvas.width;
      const ch = hudCanvas.height;
      const barH = 34;
      const vh = ch - barH;
      hudCtx.fillStyle = '#0d1117';
      hudCtx.fillRect(0, 0, cw, ch);
      hudCtx.drawImage(video, 0, 0, cw, vh);
      hudCtx.fillStyle = 'rgba(13, 17, 23, 0.94)';
      hudCtx.fillRect(0, vh, cw, barH);
      hudCtx.strokeStyle = '#30363d';
      hudCtx.beginPath();
      hudCtx.moveTo(0, vh);
      hudCtx.lineTo(cw, vh);
      hudCtx.stroke();
      hudCtx.fillStyle = '#3fb950';
      hudCtx.beginPath();
      hudCtx.arc(18, vh + 17, 4.5, 0, Math.PI * 2);
      hudCtx.fill();
      hudCtx.fillStyle = '#e6edf3';
      hudCtx.font = '600 13px Consolas, monospace';
      hudCtx.fillText(hudLine, 32, vh + 22);
      return hudCanvas.toDataURL('image/png').split(',')[1];
    };

    start().catch((err) => {
      window.__benchError = String(err);
    });
  </script>
</body>
</html>
"""

MOTION_HTML = """<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <title>SundayStream 60 FPS Motion Target</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; }
    html, body { width: 100vw; height: 100vh; overflow: hidden; background: #0d1117; color: #e6edf3; font-family: 'Segoe UI', sans-serif; }
    canvas { display: block; width: 100vw; height: 100vh; }
  </style>
</head>
<body>
  <canvas id="c"></canvas>
  <script>
    const c = document.getElementById('c');
    const ctx = c.getContext('2d');
    let frame = 0;
    const t0 = performance.now();

    function resize() {
      c.width = window.innerWidth;
      c.height = window.innerHeight;
    }
    window.addEventListener('resize', resize);
    resize();

    function draw(now) {
      frame++;
      const w = c.width, h = c.height;
      const elapsed = (now - t0) / 1000.0;

      ctx.fillStyle = '#0d1117';
      ctx.fillRect(0, 0, w, h);

      // Animated subtle grid
      ctx.strokeStyle = '#1b2330';
      ctx.lineWidth = 1;
      const off = (frame * 2) % 48;
      for (let x = off; x < w; x += 48) {
        ctx.beginPath(); ctx.moveTo(x, 0); ctx.lineTo(x, h); ctx.stroke();
      }
      for (let y = off; y < h; y += 48) {
        ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(w, y); ctx.stroke();
      }

      // Header card
      ctx.fillStyle = '#161b22';
      ctx.strokeStyle = '#30363d';
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.roundRect(40, 36, w - 80, 96, 14);
      ctx.fill();
      ctx.stroke();

      ctx.fillStyle = '#3fb950';
      ctx.beginPath();
      ctx.arc(76, 84, 10, 0, Math.PI * 2);
      ctx.fill();

      ctx.fillStyle = '#e6edf3';
      ctx.font = '700 32px Segoe UI, sans-serif';
      ctx.fillText('SundayStream Live Desktop Capture', 102, 95);

      ctx.fillStyle = '#58a6ff';
      ctx.font = '700 28px Consolas, monospace';
      const clock = `FRAME #${String(frame).padStart(5, '0')}   T+${elapsed.toFixed(2)}s`;
      ctx.fillText(clock, w - 480, 94);

      // Sweeping latency bars (left panel)
      ctx.fillStyle = '#161b22';
      ctx.beginPath();
      ctx.roundRect(40, 156, w * 0.54, h - 200, 14);
      ctx.fill();
      ctx.stroke();

      const bars = 12;
      const bw = w * 0.54 - 72;
      const topY = 196;
      const rowH = (h - 260) / bars;
      for (let i = 0; i < bars; i++) {
        const phase = elapsed * (2.2 + i * 0.18) + i * 0.5;
        const frac = 0.5 + 0.45 * Math.sin(phase);
        const y = topY + i * rowH;
        ctx.fillStyle = '#0d1117';
        ctx.fillRect(76, y, bw, rowH * 0.62);
        const grad = ctx.createLinearGradient(76, y, 76 + bw * frac, y);
        grad.addColorStop(0, '#58a6ff');
        grad.addColorStop(1, i % 2 === 0 ? '#3fb950' : '#bc8cff');
        ctx.fillStyle = grad;
        ctx.fillRect(76, y, bw * frac, rowH * 0.62);
      }

      // Orbiting radar & motion stress (right panel)
      const rx = 40 + w * 0.54 + 28;
      const rw = w - rx - 40;
      ctx.fillStyle = '#161b22';
      ctx.beginPath();
      ctx.roundRect(rx, 156, rw, h - 200, 14);
      ctx.fill();
      ctx.stroke();

      const cx = rx + rw / 2;
      const cy = 156 + (h - 200) / 2;
      const rad = Math.min(rw, h - 200) * 0.34;
      for (let r = 1; r <= 3; r++) {
        ctx.strokeStyle = '#30363d';
        ctx.beginPath();
        ctx.arc(cx, cy, (rad * r) / 3, 0, Math.PI * 2);
        ctx.stroke();
      }
      const ang = elapsed * 3.2;
      const ox = cx + Math.cos(ang) * rad;
      const oy = cy + Math.sin(ang) * rad;
      ctx.strokeStyle = '#58a6ff';
      ctx.lineWidth = 3;
      ctx.beginPath();
      ctx.moveTo(cx, cy);
      ctx.lineTo(ox, oy);
      ctx.stroke();
      ctx.fillStyle = '#3fb950';
      ctx.beginPath();
      ctx.arc(ox, oy, 14, 0, Math.PI * 2);
      ctx.fill();

      requestAnimationFrame(draw);
    }
    requestAnimationFrame(draw);
  </script>
</body>
</html>
"""


class NdjsonHostClient:
    def __init__(self, binary: Path):
        self._auth_token = secrets.token_urlsafe(32)
        env = dict(os.environ)
        env["SUNDAY_STREAM_AUTH_TOKEN"] = self._auth_token
        self.proc = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
        )
        self._lock = threading.Lock()
        self._next_id = 1
        self._stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()
        self._stderr_thread = threading.Thread(
            target=self._drain_stderr, name="host-stderr-drain", daemon=True
        )
        self._stderr_thread.start()

    def _drain_stderr(self) -> None:
        if self.proc.stderr is None:
            return
        try:
            for line in self.proc.stderr:
                with self._stderr_lock:
                    if len(self._stderr_lines) < 500:
                        self._stderr_lines.append(line.rstrip("\r\n"))
        except Exception:
            pass

    def get_stderr(self) -> list[str]:
        with self._stderr_lock:
            return list(self._stderr_lines)

    def request(self, cmd: str, payload: dict[str, Any]) -> dict[str, Any]:
        with self._lock:
            req_id = self._next_id
            self._next_id += 1
            msg = json.dumps({"id": req_id, "cmd": cmd, "authToken": self._auth_token, "payload": payload}) + "\n"
            assert self.proc.stdin is not None and self.proc.stdout is not None
            self.proc.stdin.write(msg)
            self.proc.stdin.flush()
            line = self.proc.stdout.readline()
            if not line:
                stderr = "\n".join(self.get_stderr())
                raise RuntimeError(f"Host exited unexpectedly on {cmd}: {stderr}")
            reply = json.loads(line)
            if not reply.get("ok"):
                raise RuntimeError(f"{cmd} failed ({reply.get('status')}): {reply.get('error')}")
            return reply.get("data") or {}

    def close(self) -> None:
        try:
            self.request("shutdown", {})
        except Exception:
            pass
        try:
            self.proc.wait(timeout=3)
        except Exception:
            self.proc.kill()


def start_http_server(host: NdjsonHostClient, args: argparse.Namespace) -> tuple[socketserver.TCPServer, int]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *a: Any) -> None:
            return

        def do_GET(self) -> None:
            if self.path == "/receiver":
                body = RECEIVER_HTML.encode("utf-8")
            elif self.path == "/motion":
                body = MOTION_HTML.encode("utf-8")
            else:
                self.send_response(404)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self) -> None:
            if self.path != "/api/offer":
                self.send_response(404)
                self.end_headers()
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            req = json.loads(raw.decode("utf-8"))
            try:
                data = host.request(
                    "offer",
                    {
                        "sdp": req["sdp"],
                        "fps": args.fps,
                        "maxBitrateMbps": args.bitrate_mbps,
                        "audio": False,
                        "showCursor": False,
                        "allowInput": True,
                        "maxWidth": args.width,
                        "maxHeight": args.height,
                        "codec": args.codec,
                    },
                )
                body = json.dumps(data).encode("utf-8")
                self.send_response(200)
            except Exception as exc:
                body = json.dumps({"error": str(exc)}).encode("utf-8")
                self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    class ReusableTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


async def run_benchmark(args: argparse.Namespace) -> dict[str, Any]:
    from PIL import Image
    from playwright.async_api import async_playwright

    repo_root = Path(__file__).resolve().parent.parent
    binary = Path(args.bin) if args.bin else repo_root / "target" / "release" / "sunday_stream_host.exe"
    if not binary.exists():
        raise FileNotFoundError(f"Host binary not found at {binary}. Run `cargo build --release` first.")

    edge_exe = find_edge()
    host = NdjsonHostClient(binary)
    srv, port = start_http_server(host, args)
    motion_proc: subprocess.Popen[bytes] | None = None
    motion_profile: Path | None = None

    try:
        status = host.request("status", {})
        if args.motion_window:
            motion_profile = Path(tempfile.mkdtemp(prefix="sunday_motion_"))
            motion_proc = subprocess.Popen(
                [
                    edge_exe,
                    f"--user-data-dir={motion_profile}",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--kiosk",
                    f"http://127.0.0.1:{port}/motion",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            await asyncio.sleep(1.0)

        gif_frames: list[Image.Image] = []
        async with async_playwright() as p:
            browser = await p.chromium.launch(
                executable_path=edge_exe,
                headless=True,
                args=["--autoplay-policy=no-user-gesture-required"],
            )
            try:
                page = await browser.new_page(viewport={"width": args.width, "height": args.height})
                t_nav = time.perf_counter()
                await page.goto(f"http://127.0.0.1:{port}/receiver", wait_until="domcontentloaded")

                first_stats = None
                for _ in range(400):
                    st = await page.evaluate("window.__benchStats()")
                    if st["w"] >= 320 and st["h"] >= 240 and st["rs"] >= 2:
                        first_stats = st
                        break
                    await asyncio.sleep(0.05)

                if first_stats is None:
                    err = await page.evaluate("window.__benchError || ''")
                    raise RuntimeError(f"Timed out waiting for first video frame: {err}")

                ttff_ms = (time.perf_counter() - t_nav) * 1000.0
                sid = first_stats["sessionId"]

                # Sustained measurement window
                start_bench = time.perf_counter()
                res_sampler = ProcessResourceSampler(host.proc.pid)
                res_sampler.start()
                s0 = await page.evaluate("window.__benchStats()")
                prev_bytes = (s0.get("rtp") or {}).get("bytesReceived", 0)
                prev_t = start_bench
                fps_samples: list[float] = []
                mbps_samples: list[tuple[float, float]] = []
                jitter_samples: list[float] = []
                drop_sent = False

                rec_start = 2.0
                rec_end = 5.6
                next_gif_t = rec_start
                gif_interval = 0.08  # ~12.5 FPS GIF capture
                next_diag_t = 0.5
                latest_diag: dict[str, Any] = {}

                while True:
                    now = time.perf_counter()
                    elapsed = now - start_bench
                    if elapsed >= args.duration:
                        break

                    if args.drop_bitrate_mbps is not None and not drop_sent and elapsed >= args.drop_after_sec:
                        drop_sent = True
                        host.request(
                            "session_update",
                            {
                                "sessionId": sid,
                                "updateBitrate": True,
                                "maxBitrateMbps": args.drop_bitrate_mbps,
                            },
                        )

                    if elapsed >= next_diag_t:
                        next_diag_t += 0.5
                        res_sampler.sample()
                        cur = await page.evaluate("window.__benchStats()")
                        latest_diag = host.request("session_diag", {"sessionId": sid})
                        rtp = cur.get("rtp") or {}
                        dt = max(now - prev_t, 1e-6)
                        cur_bytes = rtp.get("bytesReceived", 0)
                        mbps = ((cur_bytes - prev_bytes) * 8.0) / (dt * 1_000_000.0)
                        prev_bytes = cur_bytes
                        prev_t = now
                        if rtp.get("framesPerSecond", 0) > 0:
                            fps_samples.append(float(rtp["framesPerSecond"]))
                        mbps_samples.append((elapsed, mbps))
                        jitter_samples.append(float(rtp.get("jitterMs", 0.0)))

                    if args.record_gif and rec_start <= elapsed <= rec_end and elapsed >= next_gif_t:
                        next_gif_t += gif_interval
                        cur = await page.evaluate("window.__benchStats()")
                        rtp = cur.get("rtp") or {}
                        enc_name = latest_diag.get("encoder") or "h264_mf_hardware"
                        fps_now = rtp.get("framesPerSecond") or args.fps
                        dropped_now = cur.get("droppedVideoFrames", 0)
                        mbps_now = mbps_samples[-1][1] if mbps_samples else 0.0
                        hud = (
                            f"LIVE WEBRTC CAPTURE  |  {cur['w']}x{cur['h']} @ {fps_now:.0f} FPS  |  "
                            f"Dropped: {dropped_now}  |  {mbps_now:.1f} Mbps  |  {enc_name}"
                        )
                        b64 = await page.evaluate("(h) => window.__captureFrame(h)", hud)
                        if b64:
                            img = Image.open(io.BytesIO(base64.b64decode(b64))).convert("RGB")
                            gif_frames.append(img)

                    await asyncio.sleep(0.025)

                end_bench = time.perf_counter()
                host_resources = res_sampler.finish()
                s1 = await page.evaluate("window.__benchStats()")
                final_diag = host.request("session_diag", {"sessionId": sid})
                host.request("session_close", {"sessionId": sid})
            finally:
                await browser.close()

        if args.record_gif and gif_frames:
            out_gif = Path(args.record_gif)
            out_gif.parent.mkdir(parents=True, exist_ok=True)
            pal = [f.convert("P", palette=Image.ADAPTIVE, colors=128) for f in gif_frames]
            pal[0].save(
                out_gif,
                save_all=True,
                append_images=pal[1:],
                duration=80,
                loop=0,
                optimize=True,
            )

        dur_s = end_bench - start_bench
        decoded_delta = max(0, s1["totalVideoFrames"] - s0["totalVideoFrames"])
        dropped_delta = max(0, s1["droppedVideoFrames"] - s0["droppedVideoFrames"])
        sustained_fps = decoded_delta / max(dur_s, 1e-6)
        rtp1 = s1.get("rtp") or {}
        rtp0 = s0.get("rtp") or {}
        avg_mbps = ((rtp1.get("bytesReceived", 0) - rtp0.get("bytesReceived", 0)) * 8.0) / (
            max(dur_s, 1e-6) * 1_000_000.0
        )
        frames_enc = max(1, int(final_diag.get("framesEncoded", 0)))
        avg_encode_ms = (float(final_diag.get("totalEncodeTime", 0.0)) / frames_enc) * 1000.0

        out: dict[str, Any] = {
            "hostVersion": status.get("version"),
            "resolution": f"{s1['w']}x{s1['h']}",
            "targetFps": args.fps,
            "durationSec": round(dur_s, 2),
            "ttffMs": round(ttff_ms, 1),
            "decodedFrames": decoded_delta,
            "droppedFrames": dropped_delta,
            "sustainedFps": round(sustained_fps, 1),
            "avgBitrateMbps": round(avg_mbps, 2),
            "avgJitterMs": round(sum(jitter_samples) / max(len(jitter_samples), 1), 2),
            "hostFramesEncoded": final_diag.get("framesEncoded"),
            "avgHostEncodeMs": round(avg_encode_ms, 2),
            "slabDrops": final_diag.get("slabDrops", 0),
            "rtxPacketsSent": final_diag.get("rtxPacketsSent", 0),
            "twccFeedbackCount": final_diag.get("twccFeedbackCount", 0),
            "encoder": final_diag.get("encoder"),
            "capture": final_diag.get("capture"),
            "colorConvert": final_diag.get("colorConvert"),
            "codec": rtp1.get("codec") or args.codec,
            "hostResources": host_resources,
            "gifPath": args.record_gif if gif_frames else None,
            "gifFrames": len(gif_frames),
        }
        if args.drop_bitrate_mbps is not None:
            before_vals = [m for (t, m) in mbps_samples if t <= args.drop_after_sec]
            after_vals = [m for (t, m) in mbps_samples if t >= args.drop_after_sec + 1.0]
            out["dropBitrateMbps"] = args.drop_bitrate_mbps
            out["dropAfterSec"] = args.drop_after_sec
            out["beforeDropAvgMbps"] = round(sum(before_vals) / max(len(before_vals), 1), 2)
            out["afterDropAvgMbps"] = round(sum(after_vals) / max(len(after_vals), 1), 2)
        if args.show_host_stderr:
            out["hostStderr"] = host.get_stderr()
        return out
    finally:
        if motion_proc is not None:
            try:
                motion_proc.terminate()
                motion_proc.wait(timeout=3)
            except Exception:
                motion_proc.kill()
        if motion_profile is not None:
            shutil.rmtree(motion_profile, ignore_errors=True)
        srv.shutdown()
        srv.server_close()
        host.close()


def main() -> int:
    ap = argparse.ArgumentParser(description="SundayStream WebRTC sustained E2E benchmark")
    ap.add_argument("--bin", help="Path to sunday_stream_host.exe (default: target/release/sunday_stream_host.exe)")
    ap.add_argument("--duration", type=float, default=10.0, help="Measurement window in seconds (default: 10)")
    ap.add_argument("--fps", type=int, default=60, help="Target FPS (30/60/90/120)")
    ap.add_argument("--width", type=int, default=1280, help="Max stream width")
    ap.add_argument("--height", type=int, default=720, help="Max stream height")
    ap.add_argument("--bitrate-mbps", type=float, default=15.0, help="Max bitrate in Mbps")
    ap.add_argument("--codec", default="H264", help="Preferred codec (H264 or H265)")
    ap.add_argument("--motion-window", action="store_true", help="Open fullscreen 60 FPS synthetic motion target")
    ap.add_argument("--record-gif", help="Optional path to save real decoded WebRTC demo GIF")
    ap.add_argument("--drop-bitrate-mbps", type=float, default=None, help="Optional mid-session bitrate cap update (Mbps)")
    ap.add_argument("--drop-after-sec", type=float, default=5.0, help="Seconds into window before sending bitrate cap update")
    ap.add_argument("--show-host-stderr", action="store_true", help="Include host stderr lines in JSON output")
    args = ap.parse_args()

    result = asyncio.run(run_benchmark(args))
    print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
