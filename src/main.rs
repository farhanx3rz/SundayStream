mod audio;
mod auth;
mod bwe;
mod capture;
mod display;
mod encoder;
mod focus;
mod gpu_convert;
mod input;
mod protocol;
mod rtp_packetizer;
mod session;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use uuid::Uuid;
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::auth::AuthGate;
use crate::display::{collect_host_ips, computer_name, enumerate_displays};
use crate::encoder::probe_hardware_hevc;
use crate::protocol::{
    parse_bitrate_bps, parse_fps, parse_max_size, validate_offer_sdp, IceCandidatePayload,
    NdjsonReply, NdjsonRequest, OfferPayload, UpdatePayload, MAX_NDJSON_LINE_BYTES,
};
use crate::session::StreamSession;

enum BoundedLine {
    Eof,
    TooLarge,
    Line(String),
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::with_capacity(1024);
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            return Ok(BoundedLine::Line(
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                reader.consume(take);
                return Ok(BoundedLine::TooLarge);
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(BoundedLine::Line(
                String::from_utf8_lossy(&buf).into_owned(),
            ));
        }
        let len = avail.len();
        if buf.len() + len > max_bytes {
            reader.consume(len);
            loop {
                let rest = reader.fill_buf()?;
                if rest.is_empty() {
                    break;
                }
                if let Some(pos) = rest.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let rlen = rest.len();
                reader.consume(rlen);
            }
            return Ok(BoundedLine::TooLarge);
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn allow_high_timer_resolution() {
    unsafe {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: 1,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

fn write_reply<T: serde::Serialize>(reply: &NdjsonReply<T>) {
    if let Ok(line) = serde_json::to_string(reply) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        allow_high_timer_resolution();
        let _com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _mf_hr = MFStartup(MF_VERSION, MFSTARTUP_LITE);

        let hevc_supported = Arc::new(AtomicBool::new(false));
        {
            let hevc_flag = Arc::clone(&hevc_supported);
            std::thread::spawn(move || {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                if probe_hardware_hevc() {
                    hevc_flag.store(true, Ordering::Release);
                }
                if hr.is_ok() {
                    CoUninitialize();
                }
            });
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let sessions: Arc<Mutex<HashMap<String, Arc<StreamSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let process_ready_at_ms = now_epoch_ms();
        let mut auth_gate = AuthGate::from_env();

        let stdin = io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        loop {
            let line = match read_bounded_line(&mut reader, MAX_NDJSON_LINE_BYTES) {
                Ok(BoundedLine::Eof) => break,
                Ok(BoundedLine::TooLarge) => {
                    write_reply(&NdjsonReply::err(
                        Value::String(String::new()),
                        413,
                        "Request exceeds 256 KiB limit",
                    ));
                    continue;
                }
                Ok(BoundedLine::Line(l)) => l,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req: NdjsonRequest = match serde_json::from_str(trimmed) {
                Ok(r) => r,
                Err(_) => {
                    write_reply(&NdjsonReply::err(
                        Value::String(String::new()),
                        400,
                        "Invalid JSON request",
                    ));
                    continue;
                }
            };

            let req_id = req.id.clone();
            let cmd = req.cmd.as_str();
            let req_token = req
                .auth_token
                .as_deref()
                .or_else(|| req.payload.get("authToken").and_then(|v| v.as_str()))
                .map(|s| s.to_string());

            if cmd != "status" {
                if let Err((code, msg)) = auth_gate.verify(req_token.as_deref()) {
                    write_reply(&NdjsonReply::err(req_id, code, msg));
                    continue;
                }
            }

            if cmd == "shutdown" {
                rt.block_on(async {
                    let mut map = sessions.lock().await;
                    let all: Vec<Arc<StreamSession>> = map.drain().map(|(_, v)| v).collect();
                    drop(map);
                    for s in all {
                        s.close().await;
                    }
                });
                write_reply(&NdjsonReply::ok(req_id, json!({ "shutdown": true })));
                break;
            }

            let ctx = HostCtx {
                sessions: &sessions,
                hevc_flag: &hevc_supported,
                process_ready_at_ms,
                auth_gate: &auth_gate,
            };
            rt.block_on(async {
                handle_command(req_id, cmd, req.payload, &ctx, req_token.as_deref()).await;
            });
        }

        rt.block_on(async {
            let mut map = sessions.lock().await;
            let all: Vec<Arc<StreamSession>> = map.drain().map(|(_, v)| v).collect();
            drop(map);
            for s in all {
                s.close().await;
            }
        });

        std::process::exit(0);
    }
}

async fn prune_expired(sessions: &Mutex<HashMap<String, Arc<StreamSession>>>) {
    let expired: Vec<(String, Arc<StreamSession>)> = {
        let map = sessions.lock().await;
        map.iter()
            .filter(|(_, s)| s.expired())
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    if !expired.is_empty() {
        let mut map = sessions.lock().await;
        for (k, _) in &expired {
            map.remove(k);
        }
        drop(map);
        for (_, s) in expired {
            s.close().await;
        }
    }
}

struct HostCtx<'a> {
    sessions: &'a Mutex<HashMap<String, Arc<StreamSession>>>,
    hevc_flag: &'a AtomicBool,
    process_ready_at_ms: u64,
    auth_gate: &'a AuthGate,
}

async fn handle_command(
    req_id: Value,
    cmd: &str,
    payload: Value,
    ctx: &HostCtx<'_>,
    req_token: Option<&str>,
) {
    let sessions = ctx.sessions;
    let hevc_flag = ctx.hevc_flag;
    let process_ready_at_ms = ctx.process_ready_at_ms;
    let auth_gate = ctx.auth_gate;
    match cmd {
        "status" => {
            prune_expired(sessions).await;
            let auth_required = auth_gate.auth_required();
            let authed = auth_gate.is_valid_readonly(req_token);
            let displays = if authed {
                enumerate_displays()
            } else {
                Vec::new()
            };
            let ips = if authed {
                collect_host_ips()
            } else {
                Vec::new()
            };
            let hevc = hevc_flag.load(Ordering::Acquire);
            let codecs = if hevc {
                vec!["H265", "H264"]
            } else {
                vec!["H264"]
            };
            let map = sessions.lock().await;
            let diags: Vec<_> = if authed {
                map.values().map(|s| s.diagnostics()).collect()
            } else {
                Vec::new()
            };
            let connections = if authed { diags.len() } else { 0 };
            let uptime_ms = now_epoch_ms().saturating_sub(process_ready_at_ms);
            write_reply(&NdjsonReply::ok(
                req_id,
                json!({
                    "name": computer_name(),
                    "platform": "windows",
                    "deviceType": "pc",
                    "version": "sunday-stream-rust-2",
                    "processReadyAtMs": process_ready_at_ms,
                    "uptimeMs": uptime_ms,
                    "hevcSupported": hevc,
                    "screenRecording": authed && !displays.is_empty(),
                    "accessibility": true,
                    "stylus": true,
                    "sameDevice": false,
                    "localSettings": false,
                    "direct": true,
                    "authRequired": auth_required,
                    "codecs": codecs,
                    "displays": displays,
                    "hostIps": ips,
                    "connections": connections,
                    "viewing": connections > 0,
                    "sessions": diags,
                }),
            ));
        }
        "control_state" => {
            let method = payload
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("GET");
            if method == "POST" {
                let all: Vec<Arc<StreamSession>> = {
                    let mut map = sessions.lock().await;
                    map.drain().map(|(_, v)| v).collect()
                };
                for s in all {
                    s.close().await;
                }
            } else {
                prune_expired(sessions).await;
            }
            let active = !sessions.lock().await.is_empty();
            write_reply(&NdjsonReply::ok(
                req_id,
                json!({
                    "supported": true,
                    "platform": "windows",
                    "maxSessions": 4,
                    "viewing": active,
                }),
            ));
        }
        "offer" => {
            let offer: OfferPayload = match serde_json::from_value(payload) {
                Ok(p) => p,
                Err(e) => {
                    write_reply(&NdjsonReply::err(
                        req_id,
                        400,
                        format!("Invalid offer payload: {e}"),
                    ));
                    return;
                }
            };
            let Some(sdp) = offer.sdp.filter(|s| !s.is_empty()) else {
                write_reply(&NdjsonReply::err(req_id, 400, "Missing sdp"));
                return;
            };
            if let Err(e) = validate_offer_sdp(&sdp) {
                write_reply(&NdjsonReply::err(req_id, 400, e));
                return;
            }

            if let Some(existing_sid) = offer.session_id.filter(|s| !s.is_empty()) {
                prune_expired(sessions).await;
                let existing = sessions.lock().await.get(&existing_sid).cloned();
                let Some(sess) = existing else {
                    write_reply(&NdjsonReply::err(req_id, 404, "Session closed"));
                    return;
                };
                let audio = offer.audio.unwrap_or(true);
                match sess.renegotiate_offer(sdp, audio).await {
                    Ok(ans_sdp) => {
                        let diag = sess.diagnostics();
                        write_reply(&NdjsonReply::ok(
                            req_id,
                            json!({
                                "sessionID": existing_sid,
                                "sessionId": existing_sid,
                                "id": existing_sid,
                                "type": "answer",
                                "sdp": ans_sdp,
                                "displayID": diag.display_id,
                                "diagnostics": diag,
                            }),
                        ));
                    }
                    Err(e) => write_reply(&NdjsonReply::err(req_id, 400, e)),
                }
                return;
            }

            let fps = match parse_fps(offer.fps, 120) {
                Ok(v) => v,
                Err(e) => {
                    write_reply(&NdjsonReply::err(req_id, 400, e));
                    return;
                }
            };
            let bitrate_bps = match parse_bitrate_bps(offer.max_bitrate_mbps) {
                Ok(v) => v,
                Err(e) => {
                    write_reply(&NdjsonReply::err(req_id, 400, e));
                    return;
                }
            };
            let max_size =
                match parse_max_size(&offer.max_size, None, offer.max_width, offer.max_height) {
                    Ok(v) => v,
                    Err(e) => {
                        write_reply(&NdjsonReply::err(req_id, 400, e));
                        return;
                    }
                };

            let displays = enumerate_displays();
            if displays.is_empty() {
                write_reply(&NdjsonReply::err(req_id, 404, "No displays available"));
                return;
            }
            let target = if let Some(ref did) = offer.display_id {
                match displays.iter().find(|d| d.id == *did) {
                    Some(d) => d.clone(),
                    None => {
                        write_reply(&NdjsonReply::err(req_id, 404, "Display unavailable"));
                        return;
                    }
                }
            } else {
                displays
                    .iter()
                    .find(|d| d.primary)
                    .unwrap_or(&displays[0])
                    .clone()
            };

            prune_expired(sessions).await;
            if sessions.lock().await.len() >= 4 {
                write_reply(&NdjsonReply::err(req_id, 503, "Host session limit reached"));
                return;
            }

            let sid = Uuid::new_v4().to_string();
            let disp_id = target.id.clone();
            let hevc = hevc_flag.load(Ordering::Acquire);
            match StreamSession::create_and_answer(
                sid.clone(),
                target,
                sdp,
                fps,
                bitrate_bps,
                offer.audio.unwrap_or(true),
                offer.show_cursor.unwrap_or(false),
                offer.allow_input.unwrap_or(false),
                max_size,
                offer.stun_server,
                offer.ice_servers,
                offer.codec,
                offer.preferred_codec,
                hevc,
            )
            .await
            {
                Ok((sess, ans_sdp)) => {
                    let diag = sess.diagnostics();
                    sessions.lock().await.insert(sid.clone(), sess);
                    write_reply(&NdjsonReply::ok(
                        req_id,
                        json!({
                            "sessionID": sid,
                            "sessionId": sid,
                            "id": sid,
                            "type": "answer",
                            "sdp": ans_sdp,
                            "displayID": disp_id,
                            "diagnostics": diag,
                        }),
                    ));
                }
                Err(e) => write_reply(&NdjsonReply::err(req_id, 400, e)),
            }
        }
        "session_diag" => {
            let sid = payload
                .get("sessionId")
                .or_else(|| payload.get("sessionID"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let sess = sessions.lock().await.get(sid).cloned();
            match sess {
                Some(s) if !s.expired() => write_reply(&NdjsonReply::ok(req_id, s.diagnostics())),
                _ => write_reply(&NdjsonReply::err(req_id, 404, "Session closed")),
            }
        }
        "session_update" => {
            let upd: UpdatePayload = match serde_json::from_value(payload) {
                Ok(u) => u,
                Err(e) => {
                    write_reply(&NdjsonReply::err(
                        req_id,
                        400,
                        format!("Invalid update payload: {e}"),
                    ));
                    return;
                }
            };
            let sid = upd.session_id.as_deref().unwrap_or("");
            let sess = sessions.lock().await.get(sid).cloned();
            let Some(sess) = sess.filter(|s| !s.expired()) else {
                write_reply(&NdjsonReply::err(req_id, 404, "Session closed"));
                return;
            };
            let fps = match upd.fps {
                Some(f) => match parse_fps(Some(f), 60) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        write_reply(&NdjsonReply::err(req_id, 400, e));
                        return;
                    }
                },
                None => None,
            };
            let bps = if upd.update_bitrate == Some(true) || upd.max_bitrate_mbps.is_some() {
                match parse_bitrate_bps(upd.max_bitrate_mbps) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        write_reply(&NdjsonReply::err(req_id, 400, e));
                        return;
                    }
                }
            } else {
                None
            };
            let max_size = match parse_max_size(
                &upd.max_size,
                upd.update_max_size,
                upd.max_width,
                upd.max_height,
            ) {
                Ok(v) => v,
                Err(e) => {
                    write_reply(&NdjsonReply::err(req_id, 400, e));
                    return;
                }
            };

            if let Some(next_did) = upd.display_id.filter(|s| !s.is_empty()) {
                let displays = enumerate_displays();
                let Some(target) = displays.into_iter().find(|d| d.id == next_did) else {
                    write_reply(&NdjsonReply::err(req_id, 404, "Display unavailable"));
                    return;
                };
                sess.switch_display(target, fps, bps, upd.show_cursor);
            } else {
                sess.update_stream(fps, bps, upd.show_cursor, upd.allow_input, max_size);
            }

            let diag = sess.diagnostics();
            write_reply(&NdjsonReply::ok(
                req_id,
                json!({
                    "updated": true,
                    "displayID": diag.display_id,
                    "maxSizeApplied": max_size.is_some(),
                    "diagnostics": diag,
                }),
            ));
        }
        "ice_candidate" => {
            let cand: IceCandidatePayload = match serde_json::from_value(payload) {
                Ok(c) => c,
                Err(e) => {
                    write_reply(&NdjsonReply::err(
                        req_id,
                        400,
                        format!("Invalid ice_candidate payload: {e}"),
                    ));
                    return;
                }
            };
            let sid = cand.session_id.as_deref().unwrap_or("");
            let sess = sessions.lock().await.get(sid).cloned();
            let Some(sess) = sess.filter(|s| !s.expired()) else {
                write_reply(&NdjsonReply::err(req_id, 404, "Session closed"));
                return;
            };
            let cand_str = cand.candidate.unwrap_or_default();
            match sess
                .add_ice_candidate(cand_str, cand.sdp_mid, cand.sdp_mline_index)
                .await
            {
                Ok(added) => write_reply(&NdjsonReply::ok(req_id, json!({ "added": added }))),
                Err(e) => write_reply(&NdjsonReply::err(req_id, 400, e)),
            }
        }
        "session_close" => {
            let sid = payload
                .get("sessionId")
                .or_else(|| payload.get("sessionID"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let removed = sessions.lock().await.remove(sid);
            let closed = removed.is_some();
            if let Some(s) = removed {
                s.close().await;
            }
            write_reply(&NdjsonReply::ok(req_id, json!({ "closed": closed })));
        }
        _ => write_reply(&NdjsonReply::err(
            req_id,
            400,
            "Unknown stream host command",
        )),
    }
}
