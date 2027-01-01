#!/usr/bin/env python3
"""10-run correlated WebRTC connection-time benchmark for SundayStream (Stage P2).

Measures all 12 P2.1 milestones from button press to first frame shown across
LAN (no STUN) and STUN internet paths, printing median / p95 / min / max.
"""

from __future__ import annotations

import argparse
import asyncio
import http.server
import json
import os
import platform
import secrets
import shutil
import socketserver
import statistics
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path
from typing import Any

EDGE_CANDIDATES = [
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
]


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


def find_edge() -> str:
    for path in EDGE_CANDIDATES:
        if os.path.exists(path):
            return path
    found = shutil.which("msedge")
    if found:
        return found
    raise FileNotFoundError("Microsoft Edge (msedge.exe) not found")


RECEIVER_HTML = """<!doctype html>
<html>
<head><meta charset="utf-8" /><title>SundayStream Connect Bench</title></head>
<body style="margin:0;background:#000">
  <video id="screen" autoplay muted playsinline style="width:100vw;height:100vh"></video>
  <script>
    const video = document.getElementById('screen');

    window.__runConnect = async (cfg) => {
      const traceId = cfg.traceId;
      const tPressPerf = performance.now();
      const tPressEpoch = Date.now();
      const marks = { button_press_ms: 0.0 };
      const rel = () => +(performance.now() - tPressPerf).toFixed(2);

      // Clean up any previous peer connection
      if (window.__activePc) {
        try { window.__activePc.close(); } catch {}
        window.__activePc = null;
      }
      video.srcObject = null;

      // 1. Check host status / readiness
      const stResp = await fetch('/api/status?trace=' + encodeURIComponent(traceId), { cache: 'no-store' });
      const st = await stResp.json();
      marks.host_process_ready_ms = rel();

      const iceServers = cfg.iceServers || [];
      const pc = new RTCPeerConnection({ iceServers });
      window.__activePc = pc;
      pc.addTransceiver('video', { direction: 'recvonly' });
      const dc = pc.createDataChannel('input');
      dc.binaryType = 'arraybuffer';

      let sessionId = null;
      const pendingCands = [];
      const flushCandidate = (cand) => {
        if (!sessionId || !cand || !cand.candidate) return;
        if (cand.candidate.includes('.local')) return;
        fetch('/api/sessions/' + encodeURIComponent(sessionId) + '/candidate', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            candidate: cand.candidate,
            sdpMid: cand.sdpMid,
            sdpMLineIndex: cand.sdpMLineIndex,
          }),
        }).catch(() => {});
      };

      pc.onicecandidate = (ev) => {
        if (!ev.candidate) return;
        if (sessionId && cfg.trickleIce) {
          flushCandidate(ev.candidate);
        } else if (cfg.trickleIce) {
          pendingCands.push(ev.candidate);
        }
      };

      pc.oniceconnectionstatechange = () => {
        const s = pc.iceConnectionState;
        if ((s === 'connected' || s === 'completed') && marks.ice_connected_ms === undefined) {
          marks.ice_connected_ms = rel();
        }
      };

      pc.onconnectionstatechange = () => {
        if (pc.connectionState === 'connected' && marks.dtls_connected_ms === undefined) {
          marks.dtls_connected_ms = rel();
        }
      };

      const shownPromise = new Promise((resolve) => {
        let done = false;
        const finish = () => {
          if (done) return;
          done = true;
          marks.first_frame_shown_ms = rel();
          resolve();
        };
        if (typeof video.requestVideoFrameCallback === 'function') {
          video.requestVideoFrameCallback(() => finish());
        }
        video.onloadeddata = () => {
          if (video.videoWidth > 0 && typeof video.requestVideoFrameCallback !== 'function') {
            finish();
          }
        };
        video.onplaying = () => {
          if (video.videoWidth > 0 && typeof video.requestVideoFrameCallback !== 'function') {
            finish();
          }
        };
      });

      pc.ontrack = (ev) => {
        if (ev.track.kind === 'video') {
          video.srcObject = ev.streams[0] || new MediaStream([ev.track]);
          video.play().catch(() => {});
        }
      };

      const offer = await pc.createOffer();
      await pc.setLocalDescription(offer);

      if (cfg.legacyGather) {
        if (iceServers.length > 0 && pc.iceGatheringState !== 'complete') {
          await new Promise((resolve) => {
            let settled = false;
            let relayTimer = null;
            const finish = () => {
              if (settled) return;
              settled = true;
              clearTimeout(maxT);
              if (relayTimer) clearTimeout(relayTimer);
              pc.removeEventListener('icegatheringstatechange', onS);
              pc.removeEventListener('icecandidate', onC);
              resolve();
            };
            const onS = () => { if (pc.iceGatheringState === 'complete') finish(); };
            const onC = (e) => {
              if (!e.candidate) return finish();
              if (e.candidate.type === 'relay' && !relayTimer) relayTimer = setTimeout(finish, 150);
            };
            const maxT = setTimeout(finish, 1500);
            pc.addEventListener('icegatheringstatechange', onS);
            pc.addEventListener('icecandidate', onC);
          });
        }
      } else if (iceServers.length > 0 && pc.iceGatheringState !== 'complete') {
        const hasTurn = iceServers.some((s) => {
          const urls = Array.isArray(s.urls) ? s.urls : [s.urls];
          return urls.some((u) => typeof u === 'string' && (u.startsWith('turn:') || u.startsWith('turns:')));
        });
        await new Promise((resolve) => {
          let settled = false;
          let earlyTimer = null;
          const finish = () => {
            if (settled) return;
            settled = true;
            clearTimeout(maxT);
            if (earlyTimer) clearTimeout(earlyTimer);
            pc.removeEventListener('icegatheringstatechange', onS);
            pc.removeEventListener('icecandidate', onC);
            resolve();
          };
          const onS = () => { if (pc.iceGatheringState === 'complete') finish(); };
          const onC = (e) => {
            if (!e.candidate) return finish();
            const typ = e.candidate.type;
            if ((!hasTurn && typ === 'srflx') || (hasTurn && typ === 'relay')) {
              if (!earlyTimer) earlyTimer = setTimeout(finish, hasTurn ? 80 : 60);
            }
          };
          const maxT = setTimeout(finish, hasTurn ? 900 : 450);
          pc.addEventListener('icegatheringstatechange', onS);
          pc.addEventListener('icecandidate', onC);
        });
      }

      const offerReq = {
        sdp: pc.localDescription.sdp,
        fps: cfg.fps,
        maxBitrateMbps: cfg.bitrateMbps,
        audio: false,
        showCursor: false,
        allowInput: true,
        maxWidth: cfg.width,
        maxHeight: cfg.height,
        codec: cfg.codec,
        traceId,
      };
      if (iceServers.length > 0) offerReq.iceServers = iceServers;
      if (cfg.stunServer) offerReq.stunServer = cfg.stunServer;

      marks.offer_sent_ms = rel();
      const offerResp = await fetch('/api/offer', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(offerReq),
      });
      const ans = await offerResp.json();
      if (!offerResp.ok) throw new Error(ans.error || 'offer failed');
      sessionId = ans.sessionId || ans.sessionID;

      if (cfg.trickleIce) {
        while (pendingCands.length > 0) {
          flushCandidate(pendingCands.shift());
        }
      }

      await pc.setRemoteDescription({ type: 'answer', sdp: ans.sdp });
      marks.answer_applied_ms = rel();

      // Poll getStats for first_frame_decoded_ms while waiting for shownPromise
      let stopPoll = false;
      const pollDecoded = (async () => {
        while (!stopPoll) {
          try {
            const stats = await pc.getStats();
            stats.forEach((r) => {
              if (r.type === 'inbound-rtp' && r.kind === 'video' && (r.framesDecoded || 0) >= 1) {
                if (marks.first_frame_decoded_ms === undefined) {
                  marks.first_frame_decoded_ms = rel();
                }
              }
            });
          } catch {}
          if (marks.first_frame_decoded_ms !== undefined) break;
          await new Promise((r) => setTimeout(r, 15));
        }
      })();

      await Promise.race([
        shownPromise,
        new Promise((_, reject) => setTimeout(() => reject(new Error('first frame timeout')), 20000)),
      ]);
      stopPoll = true;
      await pollDecoded;

      if (marks.ice_connected_ms === undefined) marks.ice_connected_ms = marks.dtls_connected_ms;
      if (marks.first_frame_decoded_ms === undefined) marks.first_frame_decoded_ms = marks.first_frame_shown_ms;

      // Read selected candidate pair
      let candidatePair = null;
      try {
        const stats = await pc.getStats();
        const locals = {};
        const remotes = {};
        stats.forEach((r) => {
          if (r.type === 'local-candidate') locals[r.id] = r;
          if (r.type === 'remote-candidate') remotes[r.id] = r;
        });
        stats.forEach((r) => {
          if (r.type === 'candidate-pair' && (r.selected || (r.nominated && r.state === 'succeeded'))) {
            const lc = locals[r.localCandidateId] || {};
            const rc = remotes[r.remoteCandidateId] || {};
            candidatePair = {
              localType: lc.candidateType || 'unknown',
              remoteType: rc.candidateType || 'unknown',
              protocol: lc.protocol || '',
            };
          }
        });
      } catch {}

      return {
        traceId,
        sessionId,
        buttonPressEpochMs: tPressEpoch,
        marks,
        proxyTimings: ans._proxyTimings || {},
        candidatePair,
      };
    };
  </script>
</body>
</html>
"""


class NdjsonHostClient:
    def __init__(self, binary: Path):
        t0 = time.perf_counter()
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
        self._spawn_t0 = t0
        self._stderr_lines: list[str] = []
        threading.Thread(target=self._drain_stderr, daemon=True).start()

    def _drain_stderr(self) -> None:
        if self.proc.stderr is None:
            return
        try:
            for line in self.proc.stderr:
                if len(self._stderr_lines) < 500:
                    self._stderr_lines.append(line.rstrip("\r\n"))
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


def start_http_proxy(host: NdjsonHostClient) -> tuple[socketserver.TCPServer, int]:
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a: Any) -> None:
            return

        def _send_json(self, code: int, obj: Any) -> None:
            body = json.dumps(obj).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            if self.path.startswith("/receiver"):
                body = RECEIVER_HTML.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif self.path.startswith("/api/status"):
                try:
                    data = host.request("status", {})
                    self._send_json(200, data)
                except Exception as exc:
                    self._send_json(500, {"error": str(exc)})
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            req = json.loads(raw.decode("utf-8"))
            if self.path == "/api/offer":
                t_recv = time.time() * 1000.0
                try:
                    payload = {k: v for k, v in req.items() if k != "traceId"}
                    data = host.request("offer", payload)
                    t_ans = time.time() * 1000.0
                    data["_proxyTimings"] = {
                        "offerReceivedEpochMs": t_recv,
                        "answerCreatedEpochMs": t_ans,
                    }
                    self._send_json(200, data)
                except Exception as exc:
                    self._send_json(500, {"error": str(exc)})
            elif self.path.startswith("/api/sessions/") and self.path.endswith("/candidate"):
                parts = self.path.split("/")
                sid = parts[3] if len(parts) >= 5 else ""
                try:
                    data = host.request(
                        "ice_candidate",
                        {
                            "sessionId": sid,
                            "candidate": req.get("candidate"),
                            "sdpMid": req.get("sdpMid"),
                            "sdpMLineIndex": req.get("sdpMLineIndex"),
                        },
                    )
                    self._send_json(200, data)
                except Exception as exc:
                    self._send_json(404, {"error": str(exc)})
            else:
                self._send_json(404, {"error": "not found"})

    class ReusableTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
        allow_reuse_address = True
        daemon_threads = True

    srv = ReusableTCPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, port


def pct(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 1)


async def run_bench(args: argparse.Namespace) -> dict[str, Any]:
    from playwright.async_api import async_playwright

    repo_root = Path(__file__).resolve().parent.parent
    binary = Path(args.bin) if args.bin else repo_root / "target" / "release" / "sunday_stream_host.exe"
    if not binary.exists():
        raise FileNotFoundError(f"Host binary not found at {binary}")

    edge_exe = find_edge()
    t_host_start = time.perf_counter()
    host = NdjsonHostClient(binary)
    status = host.request("status", {})
    host_cold_start_ms = round((time.perf_counter() - t_host_start) * 1000.0, 1)
    displays = status.get("displays") or []
    gpu_name = displays[0].get("gpu") if displays else None

    srv, port = start_http_proxy(host)

    ice_servers: list[dict[str, Any]] = []
    stun_server = None
    if args.stun:
        h, p_str = args.stun.rsplit(":", 1)
        ice_servers = [{"urls": [f"stun:{h}:{p_str}"]}]
        stun_server = {"host": h, "port": int(p_str)}

    runs_out: list[dict[str, Any]] = []
    try:
        async with async_playwright() as p:
            t_b0 = time.perf_counter()
            browser = await p.chromium.launch(
                executable_path=edge_exe,
                headless=True,
                args=["--autoplay-policy=no-user-gesture-required"],
            )
            browser_launch_ms = round((time.perf_counter() - t_b0) * 1000.0, 1)
            try:
                page = await browser.new_page(viewport={"width": args.width, "height": args.height})
                await page.goto(f"http://127.0.0.1:{port}/receiver", wait_until="domcontentloaded")

                for idx in range(args.runs):
                    trace_id = f"p2-{idx + 1}-{uuid.uuid4().hex[:8]}"
                    cfg = {
                        "traceId": trace_id,
                        "iceServers": ice_servers,
                        "stunServer": stun_server,
                        "fps": args.fps,
                        "bitrateMbps": args.bitrate_mbps,
                        "width": args.width,
                        "height": args.height,
                        "codec": args.codec,
                        "legacyGather": args.legacy_gather,
                        "trickleIce": not args.no_trickle,
                    }
                    res = await page.evaluate("(c) => window.__runConnect(c)", cfg)
                    sid = res["sessionId"]
                    diag = host.request("session_diag", {"sessionId": sid})
                    host.request("session_close", {"sessionId": sid})

                    marks = dict(res["marks"])
                    t0_epoch = float(res["buttonPressEpochMs"])
                    proxy_t = res.get("proxyTimings") or {}
                    host_t = diag.get("timings") or {}

                    # Prefer host epoch timestamps when present, else proxy epoch timestamps
                    def rel_epoch(val: Any) -> float | None:
                        if isinstance(val, (int, float)) and val > 0:
                            return round(max(0.0, float(val) - t0_epoch), 1)
                        return None

                    offer_rx = rel_epoch(host_t.get("offerReceivedMs")) or rel_epoch(
                        proxy_t.get("offerReceivedEpochMs")
                    )
                    ans_tx = rel_epoch(host_t.get("answerCreatedMs")) or rel_epoch(
                        proxy_t.get("answerCreatedEpochMs")
                    )
                    if offer_rx is not None:
                        marks["offer_received_ms"] = offer_rx
                    if ans_tx is not None:
                        marks["answer_created_ms"] = ans_tx
                    if rel_epoch(host_t.get("firstFrameEncodedMs")) is not None:
                        marks["first_frame_encoded_ms"] = rel_epoch(host_t.get("firstFrameEncodedMs"))
                    if rel_epoch(host_t.get("firstRtpSentMs")) is not None:
                        marks["first_rtp_sent_ms"] = rel_epoch(host_t.get("firstRtpSentMs"))

                    runs_out.append(
                        {
                            "run": idx + 1,
                            "traceId": trace_id,
                            "sessionId": sid,
                            "encoder": diag.get("encoder"),
                            "candidatePair": res.get("candidatePair"),
                            "marks": marks,
                        }
                    )
            finally:
                await browser.close()
    finally:
        srv.shutdown()
        srv.server_close()
        host.close()

    keys = [
        "button_press_ms",
        "host_process_ready_ms",
        "offer_sent_ms",
        "offer_received_ms",
        "answer_created_ms",
        "answer_applied_ms",
        "ice_connected_ms",
        "dtls_connected_ms",
        "first_frame_encoded_ms",
        "first_rtp_sent_ms",
        "first_frame_decoded_ms",
        "first_frame_shown_ms",
    ]
    summary: dict[str, Any] = {}
    for k in keys:
        vals = [float(r["marks"][k]) for r in runs_out if k in r["marks"] and r["marks"][k] is not None]
        if vals:
            summary[k] = {
                "median": round(statistics.median(vals), 1),
                "p95": pct(vals, 95),
                "min": round(min(vals), 1),
                "max": round(max(vals), 1),
            }

    return {
        "commit": get_git_commit(repo_root),
        "gpu": gpu_name,
        "windowsVersion": f"{platform.platform()} ({platform.version()})",
        "networkType": "same_machine_loopback_with_stun_gathering" if args.stun else "same_machine_loopback",
        "caveat": (
            "Single Windows machine (same-machine loopback). Even with --stun, both peers run on the same host; "
            "this measures STUN gathering overhead only and does not measure two-machine LAN, internet, NAT traversal, "
            "or TURN relay performance."
        ),
        "stun": args.stun or None,
        "legacyGather": args.legacy_gather,
        "trickleIce": not args.no_trickle,
        "runs": args.runs,
        "hostColdStartMs": host_cold_start_ms,
        "browserLaunchMs": browser_launch_ms,
        "summaryMs": summary,
        "candidatePairs": [r["candidatePair"] for r in runs_out],
        "runsDetail": runs_out,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="SundayStream 10-run P2 connection-time benchmark")
    ap.add_argument("--bin", help="Path to sunday_stream_host.exe")
    ap.add_argument("--runs", type=int, default=10)
    ap.add_argument("--stun", default="", help="STUN server host:port (e.g. stun.l.google.com:19302)")
    ap.add_argument("--fps", type=int, default=60)
    ap.add_argument("--width", type=int, default=1280)
    ap.add_argument("--height", type=int, default=720)
    ap.add_argument("--bitrate-mbps", type=float, default=15.0)
    ap.add_argument("--codec", default="H264")
    ap.add_argument("--legacy-gather", action="store_true")
    ap.add_argument("--no-trickle", action="store_true")
    ap.add_argument("--out", help="Optional path to write JSON benchmark results")
    args = ap.parse_args()
    result = asyncio.run(run_bench(args))
    rendered = json.dumps(result, indent=2)
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered + "\n", encoding="utf-8")
    print(rendered)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
