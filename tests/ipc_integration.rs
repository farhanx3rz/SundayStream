use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const TEST_SDP_OFFER: &str = concat!(
    "v=0\r\n",
    "o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n",
    "s=-\r\n",
    "t=0 0\r\n",
    "a=group:BUNDLE 0 1\r\n",
    "m=video 9 UDP/TLS/RTP/SAVPF 98\r\n",
    "c=IN IP4 0.0.0.0\r\n",
    "a=ice-ufrag:testufrag1234\r\n",
    "a=ice-pwd:testpassword1234567890abcd\r\n",
    "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
    "a=setup:actpass\r\n",
    "a=mid:0\r\n",
    "a=recvonly\r\n",
    "a=rtcp-mux\r\n",
    "a=rtpmap:98 H264/90000\r\n",
    "a=fmtp:98 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n",
    "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
    "c=IN IP4 0.0.0.0\r\n",
    "a=ice-ufrag:testufrag1234\r\n",
    "a=ice-pwd:testpassword1234567890abcd\r\n",
    "a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n",
    "a=setup:actpass\r\n",
    "a=mid:1\r\n",
    "a=sctp-port:5000\r\n",
);

struct HostProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl HostProc {
    fn spawn(token: Option<&str>) -> Self {
        let bin = env!("CARGO_BIN_EXE_sunday_stream_host");
        let mut cmd = Command::new(bin);
        cmd.env_remove("SUNDAY_STREAM_AUTH_TOKEN")
            .env_remove("SUNDAY_STREAM_ALLOW_UNAUTHENTICATED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(t) = token {
            cmd.env("SUNDAY_STREAM_AUTH_TOKEN", t);
        }
        let mut child = cmd.spawn().expect("spawn sunday_stream_host");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send_raw(&mut self, raw: &str) -> Value {
        self.stdin.write_all(raw.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read reply");
        serde_json::from_str(&line).expect("valid JSON reply")
    }

    fn req(&mut self, id: u64, cmd: &str, token: Option<&str>, payload: Value) -> Value {
        let mut obj = json!({ "id": id, "cmd": cmd, "payload": payload });
        if let Some(t) = token {
            obj["authToken"] = Value::String(t.to_string());
        }
        self.send_raw(&obj.to_string())
    }
}

impl Drop for HostProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn unauthenticated_host_fails_closed_and_redacts_status() {
    let mut host = HostProc::spawn(None);

    let st = host.req(1, "status", None, json!({}));
    assert_eq!(st["ok"], true);
    assert_eq!(st["data"]["authRequired"], true);
    assert_eq!(st["data"]["displays"], json!([]));
    assert_eq!(st["data"]["hostIps"], json!([]));
    assert_eq!(st["data"]["sessions"], json!([]));

    for (id, cmd, payload) in [
        (2, "offer", json!({ "sdp": TEST_SDP_OFFER })),
        (3, "control_state", json!({ "method": "GET" })),
        (4, "shutdown", json!({})),
    ] {
        let r = host.req(id, cmd, None, payload);
        assert_eq!(r["ok"], false, "{cmd} should fail closed");
        assert_eq!(r["status"], 401);
    }
}

#[test]
fn wrong_token_triggers_lockout_and_oversized_and_malformed_lines_do_not_crash() {
    let tok = "integration-test-token-0123456789";
    let mut host = HostProc::spawn(Some(tok));

    let bad_json = host.send_raw("{not valid json");
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["status"], 400);

    let oversized = "x".repeat(260 * 1024);
    let too_large = host.send_raw(&oversized);
    assert_eq!(too_large["ok"], false);
    assert_eq!(too_large["status"], 413);

    let bad_sdp = host.req(10, "offer", Some(tok), json!({ "sdp": "invalid" }));
    assert_eq!(bad_sdp["ok"], false);
    assert_eq!(bad_sdp["status"], 400);

    for i in 0..5u64 {
        let r = host.req(
            20 + i,
            "control_state",
            Some("wrong-token"),
            json!({ "method": "GET" }),
        );
        assert_eq!(r["ok"], false);
        assert_eq!(r["status"], if i == 4 { 429 } else { 401 });
    }
}

#[test]
fn authenticated_session_lifecycle_and_session_limit() {
    let tok = "integration-test-token-abcdef012345";
    let mut host = HostProc::spawn(Some(tok));

    let st = host.req(1, "status", Some(tok), json!({}));
    assert_eq!(st["ok"], true);
    assert_eq!(st["data"]["authRequired"], true);
    assert!(st["data"]["processReadyAtMs"].as_u64().unwrap_or(0) > 0);
    assert!(st["data"]["uptimeMs"].as_u64().is_some());

    let displays = st["data"]["displays"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !displays.is_empty() {
        let mut sids = Vec::new();
        for i in 0..4u64 {
            let off = host.req(
                10 + i,
                "offer",
                Some(tok),
                json!({ "sdp": TEST_SDP_OFFER, "fps": 60, "audio": false }),
            );
            assert_eq!(off["ok"], true, "offer {i} failed: {off}");
            sids.push(off["data"]["sessionId"].as_str().unwrap().to_string());
        }

        let diag = host.req(
            20,
            "session_diag",
            Some(tok),
            json!({ "sessionId": sids[0] }),
        );
        assert_eq!(diag["ok"], true);
        assert_eq!(diag["data"]["allowInput"], false);
        assert!(
            diag["data"]["timings"]["offerReceivedMs"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        assert_eq!(diag["data"]["audioRestarts"], 0);
        assert_eq!(diag["data"]["inputEventsAccepted"], 0);

        let mdns = host.req(
            21,
            "ice_candidate",
            Some(tok),
            json!({
                "sessionId": sids[0],
                "candidate": "candidate:1 1 udp 2113937151 test.local 50000 typ host",
                "sdpMid": "0",
                "sdpMLineIndex": 0
            }),
        );
        assert_eq!(mdns["ok"], true);
        assert_eq!(mdns["data"]["added"], false);

        let over = host.req(
            22,
            "offer",
            Some(tok),
            json!({ "sdp": TEST_SDP_OFFER, "fps": 60, "audio": false }),
        );
        assert_eq!(over["ok"], false);
        assert_eq!(over["status"], 503);

        let closed = host.req(
            23,
            "session_close",
            Some(tok),
            json!({ "sessionId": sids[0] }),
        );
        assert_eq!(closed["ok"], true);
        assert_eq!(closed["data"]["closed"], true);
    }

    let bye = host.req(99, "shutdown", Some(tok), json!({}));
    assert_eq!(bye["ok"], true);
    assert_eq!(bye["data"]["shutdown"], true);
    let exit_status = host.child.wait().expect("wait shutdown");
    assert!(exit_status.success());
}
