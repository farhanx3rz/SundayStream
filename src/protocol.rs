use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_NDJSON_LINE_BYTES: usize = 256 * 1024;
pub const MAX_SDP_BYTES: usize = 128 * 1024;

#[derive(Debug, Deserialize)]
pub struct NdjsonRequest {
    #[serde(default)]
    pub id: Value,
    #[serde(default)]
    pub cmd: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, alias = "authToken")]
    pub auth_token: Option<String>,
}

pub fn validate_offer_sdp(sdp: &str) -> Result<(), String> {
    if sdp.is_empty() {
        return Err("Missing sdp".to_string());
    }
    if sdp.len() > MAX_SDP_BYTES {
        return Err("SDP offer exceeds maximum size".to_string());
    }
    if !sdp.contains("v=0") || !sdp.contains("m=video") {
        return Err("Invalid SDP offer".to_string());
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct NdjsonReply<T: Serialize> {
    pub id: Value,
    pub ok: bool,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl<T: Serialize> NdjsonReply<T> {
    pub fn ok(id: Value, data: T) -> Self {
        Self {
            id,
            ok: true,
            status: 200,
            data: Some(data),
            error: None,
        }
    }
}

impl NdjsonReply<Value> {
    pub fn err(id: Value, status: u16, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            status,
            data: None,
            error: Some(msg.into()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RectBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectBounds {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(2)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(2)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    pub id: String,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub pixel_width: i32,
    pub pixel_height: i32,
    pub refresh_rate: i32,
    pub dpi: i32,
    pub primary: bool,
    pub is_virtual: bool,
    pub gpu: String,
    pub hdr: bool,
    #[serde(skip_serializing)]
    pub bounds: RectBounds,
    #[serde(skip_serializing)]
    pub hmonitor: isize,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTimings {
    pub offer_received_ms: u64,
    pub answer_created_ms: u64,
    pub ice_connected_ms: u64,
    pub dtls_connected_ms: u64,
    pub first_frame_encoded_ms: u64,
    pub first_rtp_sent_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDiag {
    pub id: String,
    #[serde(rename = "displayID")]
    pub display_id: String,
    pub direct: bool,
    pub connection_state: String,
    pub ice_state: String,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub frames_encoded: u64,
    pub hdr: bool,
    pub connected_at_ms: u64,
    pub timings: SessionTimings,
    pub bwe_target_bps: u32,
    pub rtt_ms: f64,
    pub loss_rate: f64,
    pub nack_count: u64,
    pub rtx_packets_sent: u64,
    pub twcc_feedback_count: u64,
    pub slab_drops: u64,
    pub audio_restarts: u64,
    pub input_events_accepted: u64,
    pub input_events_rejected: u64,
    pub disconnected_for_ms: u64,
    pub allow_input: bool,
    pub bwe_scale_tier: i32,
    pub encoder_implementation: String,
    pub power_efficient_encoder: bool,
    pub frame_width: i32,
    pub frame_height: i32,
    pub frames_per_second: i32,
    pub total_encode_time: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub encoder: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub capture: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub color_convert: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error_code: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StunServer {
    pub host: String,
    pub port: u16,
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }
    match StringOrVec::deserialize(deserializer)? {
        StringOrVec::One(s) => Ok(if s.is_empty() { Vec::new() } else { vec![s] }),
        StringOrVec::Many(v) => Ok(v),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IceServerConfig {
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IceCandidatePayload {
    #[serde(alias = "sessionID")]
    pub session_id: Option<String>,
    pub candidate: Option<String>,
    #[serde(alias = "sdpMid")]
    pub sdp_mid: Option<String>,
    #[serde(alias = "sdpMLineIndex")]
    pub sdp_mline_index: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaxSizeObj {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub max_width: Option<i64>,
    pub max_height: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferPayload {
    pub sdp: Option<String>,
    #[serde(alias = "displayId")]
    pub display_id: Option<String>,
    #[serde(alias = "sessionID")]
    pub session_id: Option<String>,
    pub fps: Option<i64>,
    pub max_bitrate_mbps: Option<f64>,
    pub audio: Option<bool>,
    pub show_cursor: Option<bool>,
    pub allow_input: Option<bool>,
    pub codec: Option<String>,
    pub preferred_codec: Option<String>,
    pub max_width: Option<i64>,
    pub max_height: Option<i64>,
    pub max_size: Option<MaxSizeObj>,
    pub stun_server: Option<StunServer>,
    #[serde(default)]
    pub ice_servers: Option<Vec<IceServerConfig>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePayload {
    #[serde(alias = "sessionID")]
    pub session_id: Option<String>,
    #[serde(alias = "displayID")]
    pub display_id: Option<String>,
    pub fps: Option<i64>,
    pub update_bitrate: Option<bool>,
    pub max_bitrate_mbps: Option<f64>,
    pub show_cursor: Option<bool>,
    pub allow_input: Option<bool>,
    pub update_max_size: Option<bool>,
    pub max_width: Option<i64>,
    pub max_height: Option<i64>,
    pub max_size: Option<MaxSizeObj>,
}

pub fn parse_fps(v: Option<i64>, default: i32) -> Result<i32, String> {
    let Some(val) = v else {
        return Ok(default);
    };
    match val {
        30 | 60 | 90 | 120 => Ok(val as i32),
        _ => Err("Unsupported frame rate".to_string()),
    }
}

pub fn parse_bitrate_bps(mbps: Option<f64>) -> Result<u32, String> {
    let Some(v) = mbps else {
        return Ok(50_000_000);
    };
    if !v.is_finite() {
        return Err("Expected finite bitrate limit".to_string());
    }
    let clamped = v.clamp(1.0, 50.0);
    Ok((clamped as u32) * 1_000_000)
}

pub fn parse_max_size(
    max_size: &Option<MaxSizeObj>,
    update_max_size: Option<bool>,
    max_w: Option<i64>,
    max_h: Option<i64>,
) -> Result<Option<(i32, i32)>, String> {
    if let Some(obj) = max_size {
        let w = obj.width.or(obj.max_width).ok_or("Invalid capture size")?;
        let h = obj
            .height
            .or(obj.max_height)
            .ok_or("Invalid capture size")?;
        if (w == 0 && h == 0) || ((320..=16384).contains(&w) && (320..=16384).contains(&h)) {
            return Ok(Some((w as i32, h as i32)));
        }
        return Err("Invalid capture size".to_string());
    }
    if update_max_size == Some(true) || (max_w.is_some() && max_h.is_some()) {
        let w = max_w.unwrap_or(0);
        let h = max_h.unwrap_or(0);
        if (w == 0 && h == 0) || ((320..=16384).contains(&w) && (320..=16384).contains(&h)) {
            return Ok(Some((w as i32, h as i32)));
        }
        return Err("Invalid capture size".to_string());
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_fps_validates_supported_rates() {
        assert_eq!(parse_fps(None, 120), Ok(120));
        for fps in [30, 60, 90, 120] {
            assert_eq!(parse_fps(Some(fps), 60), Ok(fps as i32));
        }
        assert!(parse_fps(Some(45), 60).is_err());
        assert!(parse_fps(Some(240), 60).is_err());
    }

    #[test]
    fn parse_bitrate_bps_clamps_and_rejects_non_finite() {
        assert_eq!(parse_bitrate_bps(None), Ok(50_000_000));
        assert_eq!(parse_bitrate_bps(Some(0.2)), Ok(1_000_000));
        assert_eq!(parse_bitrate_bps(Some(12.0)), Ok(12_000_000));
        assert_eq!(parse_bitrate_bps(Some(999.0)), Ok(50_000_000));
        assert!(parse_bitrate_bps(Some(f64::NAN)).is_err());
        assert!(parse_bitrate_bps(Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn parse_max_size_supports_object_and_flat_fields() {
        let obj = Some(MaxSizeObj {
            width: Some(1920),
            height: Some(1080),
            max_width: None,
            max_height: None,
        });
        assert_eq!(
            parse_max_size(&obj, None, None, None),
            Ok(Some((1920, 1080)))
        );
        assert_eq!(
            parse_max_size(&None, Some(true), Some(1280), Some(720)),
            Ok(Some((1280, 720)))
        );
        assert_eq!(
            parse_max_size(&None, Some(true), Some(0), Some(0)),
            Ok(Some((0, 0)))
        );
        assert!(parse_max_size(&None, Some(true), Some(100), Some(100)).is_err());
    }

    #[test]
    fn payload_deserialization_handles_id_aliases() {
        let offer: OfferPayload = serde_json::from_value(json!({
            "sdp": "v=0",
            "displayId": "display-0",
            "sessionID": "sess-1",
            "fps": 60,
            "maxBitrateMbps": 15,
            "stunServer": { "host": "127.0.0.1", "port": 3478 }
        }))
        .unwrap();
        assert_eq!(offer.display_id.as_deref(), Some("display-0"));
        assert_eq!(offer.session_id.as_deref(), Some("sess-1"));
        assert_eq!(offer.stun_server.as_ref().map(|s| s.port), Some(3478));

        let upd: UpdatePayload = serde_json::from_value(json!({
            "sessionId": "sess-2",
            "displayID": "display-1",
            "updateBitrate": true,
            "maxBitrateMbps": 8
        }))
        .unwrap();
        assert_eq!(upd.session_id.as_deref(), Some("sess-2"));
        assert_eq!(upd.display_id.as_deref(), Some("display-1"));
        assert_eq!(upd.update_bitrate, Some(true));
    }

    #[test]
    fn ice_servers_and_candidate_deserialization() {
        let offer: OfferPayload = serde_json::from_value(json!({
            "sdp": "v=0",
            "iceServers": [
                { "urls": "stun:stun.example.com:3478" },
                {
                    "urls": ["turn:turn.example.com:3478?transport=udp", "turns:turn.example.com:443?transport=tcp"],
                    "username": "u1",
                    "credential": "c1"
                }
            ]
        }))
        .unwrap();
        let servers = offer.ice_servers.unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(servers[1].urls.len(), 2);
        assert_eq!(servers[1].username.as_deref(), Some("u1"));
        assert_eq!(servers[1].credential.as_deref(), Some("c1"));

        let cand: IceCandidatePayload = serde_json::from_value(json!({
            "sessionID": "s-99",
            "candidate": "candidate:1 1 udp 2130706431 192.168.1.5 50000 typ host",
            "sdpMid": "0",
            "sdpMLineIndex": 0
        }))
        .unwrap();
        assert_eq!(cand.session_id.as_deref(), Some("s-99"));
        assert_eq!(cand.sdp_mid.as_deref(), Some("0"));
        assert_eq!(cand.sdp_mline_index, Some(0));
    }

    #[test]
    fn ndjson_request_auth_token_and_sdp_validation() {
        let req: NdjsonRequest = serde_json::from_value(json!({
            "id": 1,
            "cmd": "status",
            "authToken": "tok-1234567890abcdef",
            "payload": {}
        }))
        .unwrap();
        assert_eq!(req.auth_token.as_deref(), Some("tok-1234567890abcdef"));

        assert!(validate_offer_sdp("v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 98\r\n").is_ok());
        assert!(validate_offer_sdp("").is_err());
        assert!(validate_offer_sdp("v=0\r\nm=audio 9\r\n").is_err());
        let oversized = format!("v=0\r\nm=video 9\r\n{}", "a".repeat(MAX_SDP_BYTES));
        assert!(validate_offer_sdp(&oversized).is_err());
    }
}
