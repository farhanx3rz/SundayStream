#!/usr/bin/env python3
"""Record both SundayStream README GIFs from real WebRTC + Win32 SendInput sessions.

Outputs:
  - assets/demo.gif (side-by-side real remote control: click, typing, window drag)
  - assets/live-demo.gif (connect from "Live View" button -> live moving stream + HUD)
  - bench/results/remote_control_demo.json
  - bench/results/live_demo_stream.json
"""

from __future__ import annotations

import asyncio
import base64
import ctypes
import http.server
import io
import json
import os
import platform
import secrets
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

from PIL import Image, ImageDraw, ImageFont, ImageGrab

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


def get_git_commit(repo_root: Path) -> str:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(repo_root), "rev-parse", "--short", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        )
        return out.strip()
    except Exception:
        return "unknown"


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


def load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    candidates = (
        [r"C:\Windows\Fonts\segoeuib.ttf", r"C:\Windows\Fonts\consolab.ttf"]
        if bold
        else [r"C:\Windows\Fonts\segoeui.ttf", r"C:\Windows\Fonts\consola.ttf"]
    )
    for path in candidates:
        if os.path.exists(path):
            try:
                return ImageFont.truetype(path, size)
            except Exception:
                pass
    return ImageFont.load_default()


HOST_WORKSPACE_HTML = """<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <title>SundayStream Host Desktop</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; user-select: none; }
    html, body {
      width: 100vw; height: 100vh; overflow: hidden;
      background: radial-gradient(circle at 20% 20%, #162032 0%, #0b1018 55%, #070a0f 100%);
      color: #e6edf3; font-family: 'Segoe UI', sans-serif;
    }
    .grid {
      position: fixed; inset: 0; opacity: 0.25;
      background-image: linear-gradient(#243044 1px, transparent 1px), linear-gradient(90deg, #243044 1px, transparent 1px);
      background-size: 48px 48px;
    }
    .win {
      position: absolute; left: 160px; top: 130px; width: 920px;
      background: #161b22; border: 2px solid #30363d; border-radius: 16px;
      box-shadow: 0 24px 64px rgba(0,0,0,0.65); overflow: hidden;
    }
    .titlebar {
      height: 62px; padding: 0 24px; background: #1f2630; border-bottom: 1px solid #30363d;
      display: flex; align-items: center; justify-content: space-between; cursor: grab;
    }
    .titlebar:active { cursor: grabbing; background: #26303d; }
    .dots { display: flex; gap: 10px; align-items: center; }
    .dot { width: 14px; height: 14px; border-radius: 50%; }
    .title { font-size: 22px; font-weight: 700; color: #e6edf3; letter-spacing: 0.2px; }
    .body { padding: 32px; display: flex; flex-direction: column; gap: 26px; }
    .row { display: flex; align-items: center; gap: 24px; }
    .btn {
      padding: 18px 34px; font-size: 24px; font-weight: 700; border-radius: 12px;
      border: 2px solid #388bfd; background: #1f6feb; color: #fff; cursor: pointer;
      transition: transform 0.08s ease, background 0.12s ease;
    }
    .btn.clicked { background: #238636; border-color: #3fb950; transform: scale(1.03); }
    .badge {
      font-size: 20px; font-weight: 600; color: #8b949e; padding: 10px 18px;
      border-radius: 10px; background: #0d1117; border: 1px solid #30363d;
    }
    .badge.active { color: #3fb950; border-color: #238636; background: rgba(35,134,54,0.12); }
    label { font-size: 20px; font-weight: 600; color: #8b949e; display: block; margin-bottom: 10px; }
    textarea {
      width: 100%; height: 130px; padding: 18px 20px; font-size: 26px; font-family: Consolas, monospace;
      color: #e6edf3; background: #0d1117; border: 2px solid #30363d; border-radius: 12px;
      outline: none; resize: none; user-select: text;
    }
    textarea:focus { border-color: #58a6ff; box-shadow: 0 0 0 4px rgba(88,166,255,0.2); }
    #cursor {
      position: fixed; left: 0; top: 0; width: 28px; height: 28px; pointer-events: none; z-index: 9999;
      transform: translate(-2px, -2px);
    }
    .ripple {
      position: fixed; width: 44px; height: 44px; border-radius: 50%;
      border: 3px solid #58a6ff; pointer-events: none; z-index: 9998;
      transform: translate(-50%, -50%) scale(0.4); opacity: 0.95;
      transition: transform 0.35s ease-out, opacity 0.35s ease-out;
    }
  </style>
</head>
<body>
  <div class="grid"></div>
  <div class="win" id="win">
    <div class="titlebar" id="titlebar">
      <div class="dots">
        <span class="dot" style="background:#f85149"></span>
        <span class="dot" style="background:#d29922"></span>
        <span class="dot" style="background:#3fb950"></span>
      </div>
      <div class="title">SundayStream Remote Workspace</div>
      <div style="width:60px"></div>
    </div>
    <div class="body">
      <div class="row">
        <button class="btn" id="actionBtn">Confirm Action</button>
        <div class="badge" id="clickBadge">Waiting for remote click</div>
      </div>
      <div>
        <label for="liveInput">Remote Keyboard Input</label>
        <textarea id="liveInput" placeholder="Click and type from remote client..."></textarea>
      </div>
    </div>
  </div>
  <svg id="cursor" viewBox="0 0 24 24">
    <path d="M3 2L3 20L8.2 14.8L12 22L14.8 20.6L11 13.4L18.5 13.4Z" fill="#ffffff" stroke="#0d1117" stroke-width="1.8" stroke-linejoin="round"/>
  </svg>
  <script>
    const win = document.getElementById('win');
    const bar = document.getElementById('titlebar');
    const btn = document.getElementById('actionBtn');
    const badge = document.getElementById('clickBadge');
    const input = document.getElementById('liveInput');
    const cursor = document.getElementById('cursor');

    let clicked = false;
    let dragStart = null;

    function reportState() {
      const r = win.getBoundingClientRect();
      fetch('/api/host-state', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          clicked,
          typedText: input.value,
          winLeft: Math.round(r.left),
          winTop: Math.round(r.top),
        }),
      }).catch(() => {});
    }

    btn.addEventListener('click', () => {
      clicked = true;
      btn.classList.add('clicked');
      btn.textContent = 'Clicked ✓';
      badge.classList.add('active');
      badge.textContent = 'OS Click Received';
      reportState();
    });

    input.addEventListener('input', reportState);

    bar.addEventListener('pointerdown', (e) => {
      bar.setPointerCapture(e.pointerId);
      const r = win.getBoundingClientRect();
      dragStart = { x: e.clientX, y: e.clientY, left: r.left, top: r.top };
    });
    bar.addEventListener('pointermove', (e) => {
      if (!dragStart) return;
      const nx = Math.max(20, Math.min(window.innerWidth - 940, dragStart.left + (e.clientX - dragStart.x)));
      const ny = Math.max(20, Math.min(window.innerHeight - 420, dragStart.top + (e.clientY - dragStart.y)));
      win.style.left = nx + 'px';
      win.style.top = ny + 'px';
    });
    bar.addEventListener('pointerup', () => {
      if (dragStart) {
        dragStart = null;
        reportState();
      }
    });

    window.addEventListener('pointermove', (e) => {
      cursor.style.left = e.clientX + 'px';
      cursor.style.top = e.clientY + 'px';
    });
    window.addEventListener('pointerdown', (e) => {
      const rip = document.createElement('div');
      rip.className = 'ripple';
      rip.style.left = e.clientX + 'px';
      rip.style.top = e.clientY + 'px';
      document.body.appendChild(rip);
      requestAnimationFrame(() => {
        rip.style.transform = 'translate(-50%, -50%) scale(1.3)';
        rip.style.opacity = '0';
      });
      setTimeout(() => rip.remove(), 380);
    });
    reportState();
  </script>
</body>
</html>
"""

HOST_STREAM_SCENE_HTML = """<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <title>SundayStream Live Desktop Scene</title>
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
    function resize() { c.width = window.innerWidth; c.height = window.innerHeight; }
    window.addEventListener('resize', resize);
    resize();

    function draw(now) {
      frame++;
      const w = c.width, h = c.height;
      const elapsed = (now - t0) / 1000.0;
      ctx.fillStyle = '#0d1117';
      ctx.fillRect(0, 0, w, h);

      ctx.strokeStyle = '#1b2330';
      ctx.lineWidth = 1;
      const off = (frame * 2) % 48;
      for (let x = off; x < w; x += 48) { ctx.beginPath(); ctx.moveTo(x, 0); ctx.lineTo(x, h); ctx.stroke(); }
      for (let y = off; y < h; y += 48) { ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(w, y); ctx.stroke(); }

      ctx.fillStyle = '#161b22';
      ctx.strokeStyle = '#30363d';
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.roundRect(44, 36, w - 88, 92, 14);
      ctx.fill();
      ctx.stroke();

      ctx.fillStyle = '#3fb950';
      ctx.beginPath(); ctx.arc(82, 82, 10, 0, Math.PI * 2); ctx.fill();
      ctx.fillStyle = '#e6edf3';
      ctx.font = '700 30px Segoe UI, sans-serif';
      ctx.fillText('Windows Desktop Session (60 FPS Motion)', 108, 92);

      ctx.fillStyle = '#58a6ff';
      ctx.font = '700 28px Consolas, monospace';
      ctx.fillText(`FRAME #${String(frame).padStart(5, '0')}  T+${elapsed.toFixed(2)}s`, w - 470, 92);

      // Left panel: sweeping motion bars
      ctx.fillStyle = '#161b22';
      ctx.beginPath(); ctx.roundRect(44, 154, w * 0.54, h - 196, 14); ctx.fill(); ctx.stroke();
      const bars = 12;
      const bw = w * 0.54 - 72;
      const topY = 192;
      const rowH = (h - 252) / bars;
      for (let i = 0; i < bars; i++) {
        const phase = elapsed * (2.2 + i * 0.18) + i * 0.5;
        const frac = 0.5 + 0.45 * Math.sin(phase);
        const y = topY + i * rowH;
        ctx.fillStyle = '#0d1117';
        ctx.fillRect(80, y, bw, rowH * 0.62);
        const grad = ctx.createLinearGradient(80, y, 80 + bw * frac, y);
        grad.addColorStop(0, '#58a6ff');
        grad.addColorStop(1, i % 2 === 0 ? '#3fb950' : '#bc8cff');
        ctx.fillStyle = grad;
        ctx.fillRect(80, y, bw * frac, rowH * 0.62);
      }

      // Right panel: orbiting motion target
      const rx = 44 + w * 0.54 + 28;
      const rw = w - rx - 44;
      ctx.fillStyle = '#161b22';
      ctx.beginPath(); ctx.roundRect(rx, 154, rw, h - 196, 14); ctx.fill(); ctx.stroke();
      const cx = rx + rw / 2;
      const cy = 154 + (h - 196) / 2;
      const rad = Math.min(rw, h - 196) * 0.34;
      for (let r = 1; r <= 3; r++) {
        ctx.strokeStyle = '#30363d';
        ctx.beginPath(); ctx.arc(cx, cy, (rad * r) / 3, 0, Math.PI * 2); ctx.stroke();
      }
      const ang = elapsed * 3.2;
      const ox = cx + Math.cos(ang) * rad;
      const oy = cy + Math.sin(ang) * rad;
      ctx.strokeStyle = '#58a6ff'; ctx.lineWidth = 3;
      ctx.beginPath(); ctx.moveTo(cx, cy); ctx.lineTo(ox, oy); ctx.stroke();
      ctx.fillStyle = '#3fb950';
      ctx.beginPath(); ctx.arc(ox, oy, 14, 0, Math.PI * 2); ctx.fill();

      requestAnimationFrame(draw);
    }
    requestAnimationFrame(draw);
  </script>
</body>
</html>
"""

CLIENT_HTML = """<!doctype html>
<html>
<head>
  <meta charset="utf-8" />
  <title>SundayStream Client</title>
  <style>
    * { box-sizing: border-box; margin: 0; padding: 0; }
    html, body {
      width: 100vw; height: 100vh; overflow: hidden;
      background: #0d1117; color: #e6edf3; font-family: 'Segoe UI', sans-serif;
    }
    #stage { position: relative; width: 100vw; height: calc(100vh - 38px); background: #000; display: flex; align-items: center; justify-content: center; }
    video { width: 100%; height: 100%; object-fit: contain; background: #000; }
    #launcher {
      position: absolute; inset: 0; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 18px;
      background: radial-gradient(circle at 50% 40%, #161b22 0%, #0d1117 100%);
    }
    #launcher.hidden { display: none; }
    .card {
      padding: 28px 36px; border-radius: 14px; background: #161b22; border: 1px solid #30363d;
      display: flex; flex-direction: column; align-items: center; gap: 14px; min-width: 340px;
    }
    .cardTitle { font-size: 20px; font-weight: 700; color: #e6edf3; }
    .cardSub { font-size: 13px; color: #8b949e; }
    #liveViewBtn {
      padding: 12px 28px; font-size: 15px; font-weight: 700; border-radius: 9px;
      border: 1px solid #388bfd; background: #1f6feb; color: #fff; cursor: pointer;
    }
    #liveViewBtn.connecting { background: #21262d; border-color: #58a6ff; color: #58a6ff; }
    #statusText { font-family: Consolas, monospace; font-size: 13px; color: #58a6ff; min-height: 18px; }
    #hud {
      height: 38px; padding: 0 14px; background: #161b22; border-top: 1px solid #30363d;
      display: flex; align-items: center; gap: 10px; font-family: Consolas, monospace; font-size: 12px; color: #e6edf3;
      white-space: nowrap; overflow: hidden;
    }
    .dot { width: 8px; height: 8px; border-radius: 50%; background: #8b949e; flex-shrink: 0; }
    .dot.live { background: #3fb950; }
    .dot.busy { background: #d29922; }
  </style>
</head>
<body>
  <div id="stage">
    <video id="screen" autoplay muted playsinline></video>
    <div id="launcher">
      <div class="card">
        <div class="cardTitle">SundayStream Standalone Demo Client</div>
        <div class="cardSub">bench/record_demos.py &bull; Same-Machine Loopback</div>
        <button id="liveViewBtn">Start WebRTC Stream</button>
        <div id="statusText">Ready &bull; Elapsed: 0.00s</div>
      </div>
    </div>
  </div>
  <div id="hud">
    <span class="dot" id="hudDot"></span>
    <span id="hudText">Idle &bull; Standalone benchmark client (same-machine loopback)</span>
  </div>
  <script>
    const video = document.getElementById('screen');
    const launcher = document.getElementById('launcher');
    const btn = document.getElementById('liveViewBtn');
    const statusText = document.getElementById('statusText');
    const hudDot = document.getElementById('hudDot');
    const hudText = document.getElementById('hudText');

    let pc = null;
    let dc = null;
    let sessionId = null;
    let tPress = null;
    let ttffMs = null;
    let moveSeq = 1;
    let prevBytes = 0;
    let prevStatsT = null;

    window.__setStatus = (txt) => { statusText.textContent = txt; };
    window.__setHud = (txt, state) => {
      hudText.textContent = txt;
      hudDot.className = 'dot' + (state ? ' ' + state : '');
    };
    window.__elapsedSec = () => (tPress === null ? 0 : (performance.now() - tPress) / 1000.0);

    window.__startConnect = async () => {
      tPress = performance.now();
      btn.classList.add('connecting');
      btn.textContent = 'Connecting...';
      hudDot.className = 'dot busy';
      statusText.textContent = 'Creating WebRTC offer... 0.00s';

      pc = new RTCPeerConnection({ iceServers: [] });
      pc.addTransceiver('video', { direction: 'recvonly' });
      dc = pc.createDataChannel('input');
      dc.binaryType = 'arraybuffer';

      const shownPromise = new Promise((resolve) => {
        let done = false;
        const finish = () => {
          if (done) return;
          done = true;
          ttffMs = +(performance.now() - tPress).toFixed(1);
          launcher.classList.add('hidden');
          resolve(ttffMs);
        };
        if (typeof video.requestVideoFrameCallback === 'function') {
          video.requestVideoFrameCallback(() => finish());
        }
        video.onloadeddata = () => {
          if (video.videoWidth > 0 && typeof video.requestVideoFrameCallback !== 'function') finish();
        };
        video.onplaying = () => {
          if (video.videoWidth > 0 && typeof video.requestVideoFrameCallback !== 'function') finish();
        };
      });

      pc.oniceconnectionstatechange = () => {
        if (ttffMs === null) {
          statusText.textContent = `ICE: ${pc.iceConnectionState} (${((performance.now() - tPress) / 1000).toFixed(2)}s)`;
        }
      };
      pc.ontrack = (ev) => {
        if (ev.track.kind === 'video') {
          video.srcObject = ev.streams[0] || new MediaStream([ev.track]);
          video.play().catch(() => {});
        }
      };

      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);
      const resp = await fetch('/api/offer', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ sdp: pc.localDescription.sdp }),
      });
      const ans = await resp.json();
      if (!resp.ok) throw new Error(ans.error || 'offer failed');
      sessionId = ans.sessionId || ans.sessionID;
      await pc.setRemoteDescription({ type: 'answer', sdp: ans.sdp });
      await shownPromise;
      return { sessionId, ttffMs };
    };

    window.__isDcOpen = () => Boolean(dc && dc.readyState === 'open');

    window.__sendMove = (nx, ny) => {
      if (!dc || dc.readyState !== 'open') return;
      const buf = new ArrayBuffer(10);
      const dv = new DataView(buf);
      dv.setUint8(0, 0x01);
      dv.setUint8(1, 0x00);
      dv.setUint16(2, nx, true);
      dv.setUint16(4, ny, true);
      dv.setUint32(6, moveSeq++, true);
      dc.send(buf);
    };

    window.__sendButton = (btnIdx, down, nx, ny) => {
      if (!dc || dc.readyState !== 'open') return;
      const buf = new ArrayBuffer(11);
      const dv = new DataView(buf);
      dv.setUint8(0, down ? 0x02 : 0x03);
      dv.setUint8(1, 0x00);
      dv.setUint8(2, btnIdx);
      dv.setUint16(3, nx, true);
      dv.setUint16(5, ny, true);
      dc.send(buf);
    };

    window.__sendKey = (code, down) => {
      if (!dc || dc.readyState !== 'open') return;
      const enc = new TextEncoder().encode(code);
      const buf = new Uint8Array(4 + enc.length);
      buf[0] = down ? 0x05 : 0x06;
      buf[3] = enc.length;
      buf.set(enc, 4);
      dc.send(buf);
    };

    window.__readStats = async () => {
      const q = video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null;
      const now = performance.now();
      let rtp = null;
      let pairInfo = null;
      if (pc) {
        const stats = await pc.getStats();
        const codecs = {};
        const locals = {};
        const remotes = {};
        let selectedPairId = null;
        stats.forEach((r) => {
          if (r.type === 'codec') codecs[r.id] = r.mimeType;
          if (r.type === 'local-candidate') locals[r.id] = r;
          if (r.type === 'remote-candidate') remotes[r.id] = r;
          if (r.type === 'transport' && r.selectedCandidatePairId) selectedPairId = r.selectedCandidatePairId;
        });
        stats.forEach((r) => {
          if (r.type === 'inbound-rtp' && r.kind === 'video') {
            const bytes = r.bytesReceived || 0;
            let mbps = null;
            if (prevStatsT !== null && now > prevStatsT) {
              mbps = ((bytes - prevBytes) * 8.0) / (((now - prevStatsT) / 1000.0) * 1_000_000.0);
            }
            prevBytes = bytes;
            prevStatsT = now;
            rtp = {
              framesDecoded: r.framesDecoded || 0,
              framesDropped: r.framesDropped || 0,
              framesPerSecond: r.framesPerSecond || 0,
              bytesReceived: bytes,
              mbps: mbps === null ? null : +mbps.toFixed(2),
              jitterMs: +((r.jitter || 0) * 1000.0).toFixed(2),
              codec: codecs[r.codecId] || '',
            };
          }
          if (r.type === 'candidate-pair' && ((selectedPairId && r.id === selectedPairId) || (r.nominated && r.state === 'succeeded'))) {
            const lc = locals[r.localCandidateId] || {};
            const rc = remotes[r.remoteCandidateId] || {};
            pairInfo = {
              localType: lc.candidateType || '',
              remoteType: rc.candidateType || '',
              rttMs: Number.isFinite(r.currentRoundTripTime) ? +(r.currentRoundTripTime * 1000.0).toFixed(2) : null,
            };
          }
        });
      }
      return {
        sessionId,
        elapsedSec: tPress === null ? 0 : +((now - tPress) / 1000.0).toFixed(2),
        ttffMs,
        w: video.videoWidth || 0,
        h: video.videoHeight || 0,
        rs: video.readyState || 0,
        totalVideoFrames: q ? q.totalVideoFrames : 0,
        droppedVideoFrames: q ? q.droppedVideoFrames : 0,
        rtp,
        pairInfo,
      };
    };

    const snapCanvas = document.createElement('canvas');
    snapCanvas.width = 640;
    snapCanvas.height = 360;
    const snapCtx = snapCanvas.getContext('2d');
    window.__snapVideo = () => {
      if (!video.videoWidth || !video.videoHeight) return null;
      snapCtx.drawImage(video, 0, 0, snapCanvas.width, snapCanvas.height);
      return snapCanvas.toDataURL('image/png').split(',')[1];
    };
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
        threading.Thread(target=self._drain_stderr, daemon=True).start()

    def _drain_stderr(self) -> None:
        if self.proc.stderr is None:
            return
        try:
            for _ in self.proc.stderr:
                pass
        except Exception:
            pass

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
                raise RuntimeError(f"Host exited unexpectedly on {cmd}")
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


def start_server(host: NdjsonHostClient, allow_input: bool) -> tuple[socketserver.TCPServer, int, dict[str, Any]]:
    host_state: dict[str, Any] = {"clicked": False, "typedText": "", "winLeft": 0, "winTop": 0}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a: Any) -> None:
            return

        def _send(self, code: int, ctype: str, body: bytes) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            if self.path == "/host-workspace":
                self._send(200, "text/html; charset=utf-8", HOST_WORKSPACE_HTML.encode("utf-8"))
            elif self.path == "/host-stream-scene":
                self._send(200, "text/html; charset=utf-8", HOST_STREAM_SCENE_HTML.encode("utf-8"))
            elif self.path == "/client":
                self._send(200, "text/html; charset=utf-8", CLIENT_HTML.encode("utf-8"))
            else:
                self._send(404, "text/plain", b"not found")

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            req = json.loads(raw.decode("utf-8"))
            if self.path == "/api/host-state":
                host_state.update(req)
                self._send(200, "application/json", b'{"ok":true}')
            elif self.path == "/api/offer":
                try:
                    data = host.request(
                        "offer",
                        {
                            "sdp": req["sdp"],
                            "fps": 60,
                            "maxBitrateMbps": 15.0,
                            "audio": False,
                            "showCursor": False,
                            "allowInput": allow_input,
                            "maxWidth": 1280,
                            "maxHeight": 720,
                            "codec": "H264",
                        },
                    )
                    self._send(200, "application/json", json.dumps(data).encode("utf-8"))
                except Exception as exc:
                    self._send(500, "application/json", json.dumps({"error": str(exc)}).encode("utf-8"))
            else:
                self._send(404, "application/json", b'{"error":"not found"}')

    class ReusableTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, port, host_state


def save_gif(frames: list[Image.Image], out_path: Path, duration_ms: int = 80, colors: int = 128) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    pal = [f.convert("P", palette=Image.ADAPTIVE, colors=colors) for f in frames]
    pal[0].save(
        out_path,
        save_all=True,
        append_images=pal[1:],
        duration=duration_ms,
        loop=0,
        optimize=True,
    )


def format_hud_text(stats: dict[str, Any], diag: dict[str, Any], encode_ms: float | None, extra_prefix: str = "") -> str:
    parts: list[str] = []
    if extra_prefix:
        parts.append(extra_prefix)
    w, h = stats.get("w", 0), stats.get("h", 0)
    if w > 0 and h > 0:
        parts.append(f"{w}x{h}")
    rtp = stats.get("rtp") or {}
    fps = rtp.get("framesPerSecond")
    if fps and fps > 0:
        parts.append(f"{fps:.0f} FPS")
    dropped = stats.get("droppedVideoFrames")
    if dropped is not None:
        parts.append(f"Drop: {dropped}")
    mbps = rtp.get("mbps")
    if mbps is not None and mbps >= 0:
        parts.append(f"{mbps:.1f} Mbps")
    if encode_ms is not None and encode_ms > 0:
        parts.append(f"Encode: {encode_ms:.2f} ms")
    pair = stats.get("pairInfo") or {}
    rtt_ms = pair.get("rttMs")
    if rtt_ms is None and isinstance(diag.get("rttMs"), (int, float)) and diag["rttMs"] > 0:
        rtt_ms = diag["rttMs"]
    if rtt_ms is not None and rtt_ms >= 0:
        parts.append(f"RTT: {rtt_ms:.1f} ms")
    cand = pair.get("remoteType") or pair.get("localType")
    if cand:
        parts.append(f"ICE: {cand}")
    return "  |  ".join(parts)


async def char_to_scancode(page: Any, ch: str) -> None:
    if ch == " ":
        await page.evaluate("() => { window.__sendKey('Space', true); window.__sendKey('Space', false); }")
        return
    if "A" <= ch <= "Z":
        code = f"Key{ch}"
        await page.evaluate(
            "(c) => { window.__sendKey('ShiftLeft', true); window.__sendKey(c, true); window.__sendKey(c, false); window.__sendKey('ShiftLeft', false); }",
            code,
        )
    elif "a" <= ch <= "z":
        code = f"Key{ch.upper()}"
        await page.evaluate(
            "(c) => { window.__sendKey(c, true); window.__sendKey(c, false); }",
            code,
        )


async def record_remote_control_gif(repo_root: Path, binary: Path, edge_exe: str) -> dict[str, Any]:
    from playwright.async_api import async_playwright

    host = NdjsonHostClient(binary)
    srv, port, host_state = start_server(host, allow_input=True)
    kiosk_profile = Path(tempfile.mkdtemp(prefix="sunday_rc_kiosk_"))
    kiosk_proc = None

    try:
        status = host.request("status", {})
        disp = status["displays"][0]
        sw, sh = int(disp["pixelWidth"]), int(disp["pixelHeight"])

        kiosk_proc = subprocess.Popen(
            [
                edge_exe,
                f"--user-data-dir={kiosk_profile}",
                "--no-first-run",
                "--no-default-browser-check",
                "--kiosk",
                f"http://127.0.0.1:{port}/host-workspace",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        await asyncio.sleep(1.5)

        frames: list[Image.Image] = []
        samples: list[dict[str, Any]] = []
        font_hdr = load_font(13, bold=True)
        font_hud = load_font(12, bold=False)

        async with async_playwright() as p:
            browser = await p.chromium.launch(
                executable_path=edge_exe,
                headless=True,
                args=["--autoplay-policy=no-user-gesture-required"],
            )
            try:
                page = await browser.new_page(viewport={"width": 860, "height": 484})
                await page.goto(f"http://127.0.0.1:{port}/client", wait_until="domcontentloaded")
                conn_res = await page.evaluate("() => window.__startConnect()")
                sid = conn_res["sessionId"]

                for _ in range(50):
                    if await page.evaluate("() => window.__isDcOpen()"):
                        break
                    await asyncio.sleep(0.05)

                # Coordinates in host workspace (1920x1080):
                # Window starts at left=160, top=130, width=920.
                # Button center: ~ (160 + 32 + 120, 130 + 62 + 32 + 34) = (312, 258)
                # Textarea center: ~ (160 + 300, 130 + 62 + 32 + 68 + 26 + 34 + 55) = (460, 407)
                # Titlebar center: ~ (160 + 460, 130 + 31) = (620, 161)
                def norm(px: float, py: float) -> tuple[int, int]:
                    return (
                        max(0, min(65535, int(round(px * 65535.0 / max(1, sw - 1))))),
                        max(0, min(65535, int(round(py * 65535.0 / max(1, sh - 1))))),
                    )

                phase_label = "1. Remote Click"
                stop_cap = False
                prev_enc_t = 0.0
                prev_enc_n = 0
                latest_diag: dict[str, Any] = {}
                latest_stats: dict[str, Any] = {}
                latest_enc_ms: float | None = None

                async def capture_loop() -> None:
                    nonlocal prev_enc_t, prev_enc_n, latest_diag, latest_stats, latest_enc_ms
                    tick = 0
                    while not stop_cap:
                        tick += 1
                        if tick % 4 == 1:
                            latest_diag = host.request("session_diag", {"sessionId": sid})
                            latest_stats = await page.evaluate("() => window.__readStats()")
                            n_enc = int(latest_diag.get("framesEncoded") or 0)
                            t_enc = float(latest_diag.get("totalEncodeTime") or 0.0)
                            if n_enc > prev_enc_n and t_enc > prev_enc_t:
                                latest_enc_ms = ((t_enc - prev_enc_t) / (n_enc - prev_enc_n)) * 1000.0
                                prev_enc_n, prev_enc_t = n_enc, t_enc
                            samples.append({"stats": latest_stats, "diag": latest_diag})

                        host_img = ImageGrab.grab().resize((420, 236), Image.Resampling.LANCZOS)
                        b64 = await page.evaluate("() => window.__snapVideo()")
                        if b64:
                            cli_img = Image.open(io.BytesIO(base64.b64decode(b64))).convert("RGB").resize((420, 236), Image.Resampling.LANCZOS)
                        else:
                            cli_img = Image.new("RGB", (420, 236), (13, 17, 23))

                        canvas = Image.new("RGB", (860, 314), (13, 17, 23))
                        draw = ImageDraw.Draw(canvas)
                        # Top bar
                        draw.rectangle([0, 0, 860, 34], fill=(22, 27, 34))
                        draw.text((12, 9), "HOST DESKTOP (Windows 11)", fill=(230, 237, 243), font=font_hdr)
                        draw.text((442, 9), "REMOTE CLIENT (WebRTC H.264)", fill=(88, 166, 255), font=font_hdr)
                        draw.text((710, 9), phase_label, fill=(63, 185, 80), font=font_hdr)
                        canvas.paste(host_img, (8, 38))
                        canvas.paste(cli_img, (432, 38))
                        # Bottom HUD
                        draw.rectangle([0, 280, 860, 314], fill=(22, 27, 34))
                        draw.line([(0, 280), (860, 280)], fill=(48, 54, 61))
                        draw.ellipse([12, 293, 20, 301], fill=(63, 185, 80))
                        hud = format_hud_text(latest_stats, latest_diag, latest_enc_ms)
                        draw.text((28, 290), hud, fill=(230, 237, 243), font=font_hud)
                        frames.append(canvas)
                        await asyncio.sleep(0.085)

                cap_task = asyncio.create_task(capture_loop())
                try:
                    # 1. Move to button and click
                    phase_label = "1. Remote Click"
                    for i in range(8):
                        t = (i + 1) / 8.0
                        nx, ny = norm(120 + (312 - 120) * t, 120 + (258 - 120) * t)
                        await page.evaluate("([x,y]) => window.__sendMove(x, y)", [nx, ny])
                        await asyncio.sleep(0.03)
                    bx, by = norm(312, 258)
                    await page.evaluate("([x,y]) => window.__sendButton(0, true, x, y)", [bx, by])
                    await asyncio.sleep(0.05)
                    await page.evaluate("([x,y]) => window.__sendButton(0, false, x, y)", [bx, by])
                    await asyncio.sleep(0.45)

                    # 2. Click textarea and type real keys
                    phase_label = "2. Remote Typing"
                    for i in range(6):
                        t = (i + 1) / 6.0
                        nx, ny = norm(312 + (460 - 312) * t, 258 + (407 - 258) * t)
                        await page.evaluate("([x,y]) => window.__sendMove(x, y)", [nx, ny])
                        await asyncio.sleep(0.025)
                    tx, ty = norm(460, 407)
                    await page.evaluate("([x,y]) => window.__sendButton(0, true, x, y)", [tx, ty])
                    await asyncio.sleep(0.04)
                    await page.evaluate("([x,y]) => window.__sendButton(0, false, x, y)", [tx, ty])
                    await asyncio.sleep(0.15)
                    for ch in "SundayStream live control":
                        await char_to_scancode(page, ch)
                        await asyncio.sleep(0.04)
                    await asyncio.sleep(0.35)

                    # 3. Drag window titlebar from (620, 161) to (980, 290)
                    phase_label = "3. Window Drag"
                    for i in range(6):
                        t = (i + 1) / 6.0
                        nx, ny = norm(460 + (620 - 460) * t, 407 + (161 - 407) * t)
                        await page.evaluate("([x,y]) => window.__sendMove(x, y)", [nx, ny])
                        await asyncio.sleep(0.025)
                    dx0, dy0 = norm(620, 161)
                    await page.evaluate("([x,y]) => window.__sendButton(0, true, x, y)", [dx0, dy0])
                    await asyncio.sleep(0.05)
                    for i in range(16):
                        t = (i + 1) / 16.0
                        nx, ny = norm(620 + (980 - 620) * t, 161 + (290 - 161) * t)
                        await page.evaluate("([x,y]) => window.__sendMove(x, y)", [nx, ny])
                        await asyncio.sleep(0.04)
                    dx1, dy1 = norm(980, 290)
                    await page.evaluate("([x,y]) => window.__sendButton(0, false, x, y)", [dx1, dy1])
                    await asyncio.sleep(0.5)
                finally:
                    stop_cap = True
                    await cap_task

                final_stats = await page.evaluate("() => window.__readStats()")
                final_diag = host.request("session_diag", {"sessionId": sid})
                host.request("session_close", {"sessionId": sid})
            finally:
                await browser.close()

        gif_path = repo_root / "assets" / "demo.gif"
        save_gif(frames, gif_path, duration_ms=85, colors=128)
        drag_dx = abs(int(host_state.get("winLeft", 160)) - 160)
        drag_dy = abs(int(host_state.get("winTop", 130)) - 130)

        result = {
            "commit": get_git_commit(repo_root),
            "gpu": disp.get("gpu"),
            "windowsVersion": f"{platform.platform()} ({platform.version()})",
            "networkType": "same_machine_loopback",
            "clientHarness": "bench/record_demos.py (standalone Edge harness, not Sunday app UI)",
            "gifPath": "assets/demo.gif",
            "gifDimensions": [860, 314],
            "gifFrames": len(frames),
            "gifSizeBytes": gif_path.stat().st_size,
            "verifiedHostActions": {
                "clicked": bool(host_state.get("clicked")),
                "typedText": host_state.get("typedText"),
                "finalWinLeft": host_state.get("winLeft"),
                "finalWinTop": host_state.get("winTop"),
                "dragDisplacementPx": round((drag_dx * drag_dx + drag_dy * drag_dy) ** 0.5, 1),
            },
            "finalStats": final_stats,
            "finalDiag": final_diag,
            "samples": samples,
        }
        res_path = repo_root / "bench" / "results" / "remote_control_demo.json"
        res_path.parent.mkdir(parents=True, exist_ok=True)
        res_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
        return result
    finally:
        if kiosk_proc is not None:
            try:
                kiosk_proc.terminate()
                kiosk_proc.wait(timeout=3)
            except Exception:
                kiosk_proc.kill()
        shutil.rmtree(kiosk_profile, ignore_errors=True)
        srv.shutdown()
        srv.server_close()
        host.close()


async def record_live_demo_gif(repo_root: Path, binary: Path, edge_exe: str) -> dict[str, Any]:
    from playwright.async_api import async_playwright

    host = NdjsonHostClient(binary)
    srv, port, _ = start_server(host, allow_input=False)
    kiosk_profile = Path(tempfile.mkdtemp(prefix="sunday_live_kiosk_"))
    kiosk_proc = None

    try:
        status = host.request("status", {})
        disp = status["displays"][0]
        kiosk_proc = subprocess.Popen(
            [
                edge_exe,
                f"--user-data-dir={kiosk_profile}",
                "--no-first-run",
                "--no-default-browser-check",
                "--kiosk",
                f"http://127.0.0.1:{port}/host-stream-scene",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        await asyncio.sleep(1.2)

        frames: list[Image.Image] = []
        gif_samples: list[dict[str, Any]] = []

        async with async_playwright() as p:
            browser = await p.chromium.launch(
                executable_path=edge_exe,
                headless=True,
                args=["--autoplay-policy=no-user-gesture-required"],
            )
            try:
                page = await browser.new_page(viewport={"width": 860, "height": 484})
                await page.goto(f"http://127.0.0.1:{port}/client", wait_until="domcontentloaded")

                # Lead-in frames showing "Live View" button before click
                for _ in range(5):
                    png = await page.screenshot(type="png")
                    frames.append(Image.open(io.BytesIO(png)).convert("RGB"))
                    await asyncio.sleep(0.08)

                # Click "Live View" and capture real connection + first ~4s of moving video
                conn_task = asyncio.create_task(page.evaluate("() => window.__startConnect()"))
                ttff_ms = None
                sid = None
                first_stream_t = None
                prev_enc_t = 0.0
                prev_enc_n = 0
                latest_enc_ms: float | None = None
                latest_diag: dict[str, Any] = {}

                while True:
                    if conn_task.done() and ttff_ms is None:
                        conn_res = conn_task.result()
                        ttff_ms = conn_res["ttffMs"]
                        sid = conn_res["sessionId"]
                        first_stream_t = time.perf_counter()

                    if sid is not None:
                        stats = await page.evaluate("() => window.__readStats()")
                        latest_diag = host.request("session_diag", {"sessionId": sid})
                        n_enc = int(latest_diag.get("framesEncoded") or 0)
                        t_enc = float(latest_diag.get("totalEncodeTime") or 0.0)
                        if n_enc > prev_enc_n and t_enc > prev_enc_t:
                            latest_enc_ms = ((t_enc - prev_enc_t) / (n_enc - prev_enc_n)) * 1000.0
                            prev_enc_n, prev_enc_t = n_enc, t_enc
                        elapsed_s = stats.get("elapsedSec", 0.0)
                        prefix = f"T+{elapsed_s:.2f}s (TTFF {ttff_ms:.0f}ms)"
                        hud = format_hud_text(stats, latest_diag, latest_enc_ms, extra_prefix=prefix)
                        await page.evaluate("(h) => window.__setHud(h, 'live')", hud)
                        gif_samples.append({"stats": stats, "diag": latest_diag, "hud": hud})
                    else:
                        el = await page.evaluate("() => window.__elapsedSec()")
                        await page.evaluate(f"() => window.__setHud('Connecting... T+{el:.2f}s', 'busy')")

                    png = await page.screenshot(type="png")
                    frames.append(Image.open(io.BytesIO(png)).convert("RGB"))

                    if first_stream_t is not None and (time.perf_counter() - first_stream_t) >= 4.0:
                        break
                    await asyncio.sleep(0.085)

                # Continue the SAME session for a full 10.0s sustained benchmark window
                s0 = await page.evaluate("() => window.__readStats()")
                t_bench0 = time.perf_counter()
                res_sampler = ProcessResourceSampler(host.proc.pid)
                res_sampler.start()
                prev_b = (s0.get("rtp") or {}).get("bytesReceived", 0)
                jitter_vals: list[float] = []
                rtt_vals: list[float] = []
                cand_type = ""

                while (time.perf_counter() - t_bench0) < 10.0:
                    await asyncio.sleep(0.5)
                    res_sampler.sample()
                    cur = await page.evaluate("() => window.__readStats()")
                    rtp = cur.get("rtp") or {}
                    pair = cur.get("pairInfo") or {}
                    if rtp.get("jitterMs") is not None:
                        jitter_vals.append(float(rtp["jitterMs"]))
                    if pair.get("rttMs") is not None:
                        rtt_vals.append(float(pair["rttMs"]))
                    if pair.get("remoteType") or pair.get("localType"):
                        cand_type = f"{pair.get('localType','')}/{pair.get('remoteType','')}"

                dur_s = time.perf_counter() - t_bench0
                host_resources = res_sampler.finish()
                s1 = await page.evaluate("() => window.__readStats()")
                final_diag = host.request("session_diag", {"sessionId": sid})
                host.request("session_close", {"sessionId": sid})
            finally:
                await browser.close()

        gif_path = repo_root / "assets" / "live-demo.gif"
        save_gif(frames, gif_path, duration_ms=85, colors=128)

        rtp1 = s1.get("rtp") or {}
        decoded_delta = max(0, int(s1["totalVideoFrames"]) - int(s0["totalVideoFrames"]))
        dropped_delta = max(0, int(s1["droppedVideoFrames"]) - int(s0["droppedVideoFrames"]))
        avg_mbps = ((int(rtp1.get("bytesReceived", 0)) - prev_b) * 8.0) / (max(dur_s, 1e-6) * 1_000_000.0)
        frames_enc = max(1, int(final_diag.get("framesEncoded", 0)))
        avg_encode_ms = (float(final_diag.get("totalEncodeTime", 0.0)) / frames_enc) * 1000.0

        result = {
            "commit": get_git_commit(repo_root),
            "gpu": disp.get("gpu"),
            "windowsVersion": f"{platform.platform()} ({platform.version()})",
            "networkType": "same_machine_loopback",
            "clientHarness": "bench/record_demos.py (standalone Edge harness, not Sunday app UI)",
            "gifPath": "assets/live-demo.gif",
            "gifDimensions": [860, 484],
            "gifFrames": len(frames),
            "gifSizeBytes": gif_path.stat().st_size,
            "sustained10s": {
                "durationSec": round(dur_s, 2),
                "resolution": f"{s1['w']}x{s1['h']}",
                "targetFps": 60,
                "ttffMs": ttff_ms,
                "decodedFrames": decoded_delta,
                "droppedFrames": dropped_delta,
                "sustainedFps": round(decoded_delta / max(dur_s, 1e-6), 1),
                "avgBitrateMbps": round(avg_mbps, 2),
                "avgJitterMs": round(sum(jitter_vals) / max(len(jitter_vals), 1), 2),
                "avgRttMs": round(sum(rtt_vals) / max(len(rtt_vals), 1), 2) if rtt_vals else None,
                "candidateType": cand_type or None,
                "hostFramesEncoded": final_diag.get("framesEncoded"),
                "avgHostEncodeMs": round(avg_encode_ms, 2),
                "slabDrops": final_diag.get("slabDrops", 0),
                "encoder": final_diag.get("encoder"),
                "capture": final_diag.get("capture"),
                "colorConvert": final_diag.get("colorConvert"),
                "codec": rtp1.get("codec") or "video/H264",
                "hostResources": host_resources,
            },
            "gifSamples": gif_samples,
        }
        res_path = repo_root / "bench" / "results" / "live_demo_stream.json"
        res_path.parent.mkdir(parents=True, exist_ok=True)
        res_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
        return result
    finally:
        if kiosk_proc is not None:
            try:
                kiosk_proc.terminate()
                kiosk_proc.wait(timeout=3)
            except Exception:
                kiosk_proc.kill()
        shutil.rmtree(kiosk_profile, ignore_errors=True)
        srv.shutdown()
        srv.server_close()
        host.close()


async def main_async() -> None:
    repo_root = Path(__file__).resolve().parent.parent
    binary = repo_root / "target" / "release" / "sunday_stream_host.exe"
    if not binary.exists():
        raise FileNotFoundError(f"Missing release binary: {binary}")
    edge_exe = find_edge()

    rc = await record_remote_control_gif(repo_root, binary, edge_exe)
    print("RECORDED demo.gif:", json.dumps({k: v for k, v in rc.items() if k != "samples"}, indent=2))

    live = await record_live_demo_gif(repo_root, binary, edge_exe)
    print("RECORDED live-demo.gif:", json.dumps({k: v for k, v in live.items() if k != "gifSamples"}, indent=2))


if __name__ == "__main__":
    asyncio.run(main_async())
