use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::sync::{mpsc, Notify};
use webrtc::api::interceptor_registry::configure_rtcp_reports;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use webrtc::rtcp::receiver_report::ReceiverReport;
use webrtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
use webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
use webrtc::rtp::extension::transport_cc_extension::TransportCcExtension;
use webrtc::rtp::extension::HeaderExtension;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTCRtpHeaderExtensionCapability, RTPCodecType,
};
use webrtc::rtp_transceiver::{RTCPFeedback, TYPE_RTCP_FB_TRANSPORT_CC};
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::audio::AudioLoopback;
use crate::bwe::{evaluate_bwe_hysteresis_at, DelayBasedBwe, RtpSendHistory};
use crate::capture::{poll_cursor_shape, scale_bgra_even, CaptureOutcome, DesktopCapturer};
use crate::encoder::{MfGpuAsyncEncoder, OpenH264Backend, VideoCodec};
use crate::focus::TextFocusProbe;
use crate::gpu_convert::GpuNv12Converter;
use crate::input::InputInjector;
use crate::protocol::{DisplayInfo, IceServerConfig, SessionDiag, SessionTimings, StunServer};
use crate::rtp_packetizer::{adaptive_playout_delay, is_keyframe, packetize_annex_b};

const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
const TRANSPORT_CC_URI: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(500);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ntp_compact_now() -> u32 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ntp_secs = dur.as_secs() + 2_208_988_800;
    let frac = ((dur.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (((ntp_secs & 0xFFFF) << 16) | ((frac >> 16) & 0xFFFF)) as u32
}

struct PendingFrame {
    data: Vec<u8>,
    rtp_ts_90k: u32,
    is_keyframe: bool,
}

struct LatestFrameState {
    pending: Option<PendingFrame>,
    awaiting_keyframe: bool,
    closed: bool,
}

struct PushOutcome {
    dropped_count: u64,
    request_keyframe: bool,
}

struct LatestFrameSlot {
    inner: Mutex<LatestFrameState>,
    notify: Notify,
}

impl LatestFrameSlot {
    fn new() -> Self {
        Self {
            inner: Mutex::new(LatestFrameState {
                pending: None,
                awaiting_keyframe: false,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    fn push(&self, data: Vec<u8>, rtp_ts_90k: u32, keyframe: bool) -> PushOutcome {
        let mut should_notify = false;
        let outcome = if let Ok(mut g) = self.inner.lock() {
            if g.closed {
                PushOutcome {
                    dropped_count: 0,
                    request_keyframe: false,
                }
            } else if keyframe {
                let replaced = g
                    .pending
                    .replace(PendingFrame {
                        data,
                        rtp_ts_90k,
                        is_keyframe: true,
                    })
                    .is_some();
                g.awaiting_keyframe = false;
                should_notify = true;
                PushOutcome {
                    dropped_count: u64::from(replaced),
                    request_keyframe: false,
                }
            } else if g.awaiting_keyframe {
                // Drop dependent P-frames until a fresh IDR arrives so the decoder never
                // receives inter-frames referencing a dropped frame.
                PushOutcome {
                    dropped_count: 1,
                    request_keyframe: true,
                }
            } else if let Some(prev) = &g.pending {
                if prev.is_keyframe {
                    // Keep the queued IDR intact; drop incoming P-frame and request a new IDR.
                    g.awaiting_keyframe = true;
                    PushOutcome {
                        dropped_count: 1,
                        request_keyframe: true,
                    }
                } else {
                    // Overwriting a queued P-frame breaks the reference chain; drop both and
                    // wait for a fresh IDR.
                    g.pending = None;
                    g.awaiting_keyframe = true;
                    PushOutcome {
                        dropped_count: 2,
                        request_keyframe: true,
                    }
                }
            } else {
                g.pending = Some(PendingFrame {
                    data,
                    rtp_ts_90k,
                    is_keyframe: false,
                });
                should_notify = true;
                PushOutcome {
                    dropped_count: 0,
                    request_keyframe: false,
                }
            }
        } else {
            PushOutcome {
                dropped_count: 0,
                request_keyframe: false,
            }
        };
        if should_notify {
            self.notify.notify_one();
        }
        outcome
    }

    fn close(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.closed = true;
            g.pending = None;
        }
        self.notify.notify_waiters();
    }

    async fn take(&self) -> Option<(Vec<u8>, u32)> {
        loop {
            {
                if let Ok(mut g) = self.inner.lock() {
                    if let Some(item) = g.pending.take() {
                        return Some((item.data, item.rtp_ts_90k));
                    }
                    if g.closed {
                        return None;
                    }
                }
            }
            self.notify.notified().await;
        }
    }
}

#[derive(Clone)]
struct SharedState {
    display: Arc<Mutex<DisplayInfo>>,
    fps: Arc<AtomicI32>,
    target_bps: Arc<AtomicU32>,
    max_bitrate_bps: Arc<AtomicU32>,
    show_cursor: Arc<AtomicBool>,
    allow_input: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    max_width: Arc<AtomicI32>,
    max_height: Arc<AtomicI32>,
    bwe_scale_tier: Arc<AtomicI32>,
    closed: Arc<AtomicBool>,

    frames_encoded: Arc<AtomicU64>,
    encode_seconds_bits: Arc<AtomicU64>,
    width: Arc<AtomicI32>,
    height: Arc<AtomicI32>,
    encoder_name: Arc<Mutex<String>>,
    capture_name: Arc<Mutex<String>>,
    color_convert_name: Arc<Mutex<String>>,
    error_msg: Arc<Mutex<String>>,
    nack_count: Arc<AtomicU64>,
    rtx_packets_sent: Arc<AtomicU64>,
    twcc_feedback_count: Arc<AtomicU64>,
    active_motion: Arc<AtomicBool>,
    slab_drops: Arc<AtomicU64>,
    rtt_ms_bits: Arc<AtomicU64>,
    loss_rate_bits: Arc<AtomicU64>,
    connected_at_ms: Arc<AtomicU64>,
    offer_received_ms: Arc<AtomicU64>,
    answer_created_ms: Arc<AtomicU64>,
    ice_connected_ms: Arc<AtomicU64>,
    first_frame_encoded_ms: Arc<AtomicU64>,
    first_rtp_sent_ms: Arc<AtomicU64>,
    disconnected_since_ms: Arc<AtomicU64>,
    input_events_accepted: Arc<AtomicU64>,
    input_events_rejected: Arc<AtomicU64>,
    client_video_ready: Arc<AtomicBool>,
    connected_signal: Arc<(Mutex<bool>, Condvar)>,
    conn_state: Arc<Mutex<String>>,
    ice_state: Arc<Mutex<String>>,
    input: Arc<Mutex<InputInjector>>,
    input_dc: Arc<Mutex<Option<Arc<RTCDataChannel>>>>,
    focus_probe: Arc<Mutex<Option<Arc<TextFocusProbe>>>>,
}

fn set_timestamp_once(slot: &AtomicU64) {
    let _ = slot.compare_exchange(0, now_epoch_ms(), Ordering::AcqRel, Ordering::Acquire);
}

fn is_mdns_candidate(candidate: &str) -> bool {
    candidate.to_ascii_lowercase().contains(".local")
}

fn build_rtc_ice_servers(
    stun_server: Option<StunServer>,
    ice_servers: Option<Vec<IceServerConfig>>,
) -> (Vec<RTCIceServer>, bool, bool) {
    let mut servers = Vec::new();
    let mut has_stun = false;
    let mut has_turn = false;

    if let Some(list) = ice_servers {
        for cfg in list {
            let urls: Vec<String> = cfg
                .urls
                .into_iter()
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty())
                .collect();
            if urls.is_empty() {
                continue;
            }
            for u in &urls {
                let lower = u.to_ascii_lowercase();
                if lower.starts_with("stun:") || lower.starts_with("stuns:") {
                    has_stun = true;
                } else if lower.starts_with("turn:") || lower.starts_with("turns:") {
                    has_turn = true;
                    has_stun = true;
                }
            }
            servers.push(RTCIceServer {
                urls,
                username: cfg.username.unwrap_or_default(),
                credential: cfg.credential.unwrap_or_default(),
            });
        }
    }

    if let Some(stun) = stun_server {
        if !stun.host.is_empty() && stun.port > 0 {
            let stun_url = format!("stun:{}:{}", stun.host, stun.port);
            let already = servers
                .iter()
                .any(|s| s.urls.iter().any(|u| u.eq_ignore_ascii_case(&stun_url)));
            if !already {
                servers.push(RTCIceServer {
                    urls: vec![stun_url],
                    ..Default::default()
                });
            }
            has_stun = true;
        }
    }

    (servers, has_stun, has_turn)
}

pub struct StreamSession {
    pub id: String,
    pc: Arc<RTCPeerConnection>,
    state: SharedState,
    created_at: Instant,
    audio_track: Arc<Mutex<Option<Arc<TrackLocalStaticSample>>>>,
    audio_loopback: Arc<Mutex<Option<AudioLoopback>>>,
    video_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    frame_slot: Arc<LatestFrameSlot>,
}

impl StreamSession {
    #[allow(clippy::too_many_arguments)]
    pub async fn create_and_answer(
        id: String,
        display: DisplayInfo,
        offer_sdp: String,
        fps: i32,
        max_bitrate_bps: u32,
        audio: bool,
        show_cursor: bool,
        allow_input: bool,
        max_size: Option<(i32, i32)>,
        stun_server: Option<StunServer>,
        ice_servers_cfg: Option<Vec<IceServerConfig>>,
        codec_pref: Option<String>,
        preferred_codec: Option<String>,
        hevc_supported: bool,
    ) -> Result<(Arc<Self>, String), String> {
        let offer_rx_ms = now_epoch_ms();
        let offer_upper = offer_sdp.to_ascii_uppercase();
        let offer_has_hevc =
            offer_upper.contains("H265/90000") || offer_upper.contains("HEVC/90000");
        let req_codec = codec_pref.unwrap_or_default().to_ascii_uppercase();
        let pref_codec = preferred_codec.unwrap_or_default().to_ascii_uppercase();

        let want_h265 = hevc_supported
            && offer_has_hevc
            && (req_codec == "H265"
                || req_codec == "HEVC"
                || ((req_codec.is_empty() || req_codec == "AUTO")
                    && (pref_codec == "H265" || pref_codec == "HEVC")));
        let selected_codec = if want_h265 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        };

        let mut me = MediaEngine::default();
        let video_fb = vec![
            RTCPFeedback {
                typ: "goog-remb".into(),
                parameter: "".into(),
            },
            RTCPFeedback {
                typ: TYPE_RTCP_FB_TRANSPORT_CC.to_owned(),
                parameter: "".into(),
            },
            RTCPFeedback {
                typ: "ccm".into(),
                parameter: "fir".into(),
            },
            RTCPFeedback {
                typ: "nack".into(),
                parameter: "".into(),
            },
            RTCPFeedback {
                typ: "nack".into(),
                parameter: "pli".into(),
            },
        ];

        if selected_codec == VideoCodec::H265 {
            me.register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_HEVC.to_owned(),
                        clock_rate: 90000,
                        channels: 0,
                        sdp_fmtp_line: "profile-id=1;level-id=156;tier-flag=0;tx-mode=SRST"
                            .to_owned(),
                        rtcp_feedback: video_fb.clone(),
                    },
                    payload_type: 96,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .map_err(|e| format!("register H265 codec: {e}"))?;
        }

        for (pt, fmtp) in [
            (
                98u8,
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            ),
            (
                100u8,
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
            ),
            (
                102u8,
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032",
            ),
        ] {
            me.register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90000,
                        channels: 0,
                        sdp_fmtp_line: fmtp.to_owned(),
                        rtcp_feedback: video_fb.clone(),
                    },
                    payload_type: pt,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .map_err(|e| format!("register H264 codec: {e}"))?;
        }

        me.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1".to_owned(),
                    rtcp_feedback: vec![],
                },
                payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )
        .map_err(|e| format!("register Opus codec: {e}"))?;

        let _ = me.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: PLAYOUT_DELAY_URI.to_owned(),
            },
            RTPCodecType::Video,
            None,
        );
        let _ = me.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: TRANSPORT_CC_URI.to_owned(),
            },
            RTPCodecType::Video,
            None,
        );

        let mut registry = Registry::new();
        registry = configure_rtcp_reports(registry);

        let (ice_servers, has_stun, has_turn) = build_rtc_ice_servers(stun_server, ice_servers_cfg);

        let mut se = SettingEngine::default();
        se.set_include_loopback_candidate(!has_stun && !has_turn);
        // Disable mDNS (.local) queries/gathering so browser .local candidates never stall ICE/DTLS.
        se.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);

        let api = APIBuilder::new()
            .with_media_engine(me)
            .with_interceptor_registry(registry)
            .with_setting_engine(se)
            .build();

        let config = RTCConfiguration {
            ice_servers,
            ..Default::default()
        };
        let pc = Arc::new(
            api.new_peer_connection(config)
                .await
                .map_err(|e| format!("new_peer_connection: {e}"))?,
        );

        let (mw, mh) = max_size.unwrap_or((0, 0));
        let bounds = display.bounds;
        let (clamped_max_bps, start_bps) = compute_initial_bitrate_bps(max_bitrate_bps);

        let state = SharedState {
            display: Arc::new(Mutex::new(display)),
            fps: Arc::new(AtomicI32::new(fps)),
            target_bps: Arc::new(AtomicU32::new(start_bps)),
            max_bitrate_bps: Arc::new(AtomicU32::new(clamped_max_bps)),
            show_cursor: Arc::new(AtomicBool::new(show_cursor)),
            allow_input: Arc::new(AtomicBool::new(allow_input)),
            force_keyframe: Arc::new(AtomicBool::new(true)),
            max_width: Arc::new(AtomicI32::new(mw)),
            max_height: Arc::new(AtomicI32::new(mh)),
            bwe_scale_tier: Arc::new(AtomicI32::new(0)),
            closed: Arc::new(AtomicBool::new(false)),
            frames_encoded: Arc::new(AtomicU64::new(0)),
            encode_seconds_bits: Arc::new(AtomicU64::new(0)),
            width: Arc::new(AtomicI32::new(bounds.width())),
            height: Arc::new(AtomicI32::new(bounds.height())),
            encoder_name: Arc::new(Mutex::new(String::new())),
            capture_name: Arc::new(Mutex::new(String::new())),
            color_convert_name: Arc::new(Mutex::new(String::new())),
            error_msg: Arc::new(Mutex::new(String::new())),
            nack_count: Arc::new(AtomicU64::new(0)),
            rtx_packets_sent: Arc::new(AtomicU64::new(0)),
            twcc_feedback_count: Arc::new(AtomicU64::new(0)),
            active_motion: Arc::new(AtomicBool::new(true)),
            slab_drops: Arc::new(AtomicU64::new(0)),
            rtt_ms_bits: Arc::new(AtomicU64::new(0)),
            loss_rate_bits: Arc::new(AtomicU64::new(0)),
            connected_at_ms: Arc::new(AtomicU64::new(0)),
            offer_received_ms: Arc::new(AtomicU64::new(offer_rx_ms)),
            answer_created_ms: Arc::new(AtomicU64::new(0)),
            ice_connected_ms: Arc::new(AtomicU64::new(0)),
            first_frame_encoded_ms: Arc::new(AtomicU64::new(0)),
            first_rtp_sent_ms: Arc::new(AtomicU64::new(0)),
            disconnected_since_ms: Arc::new(AtomicU64::new(0)),
            input_events_accepted: Arc::new(AtomicU64::new(0)),
            input_events_rejected: Arc::new(AtomicU64::new(0)),
            client_video_ready: Arc::new(AtomicBool::new(false)),
            connected_signal: Arc::new((Mutex::new(false), Condvar::new())),
            conn_state: Arc::new(Mutex::new("new".to_string())),
            ice_state: Arc::new(Mutex::new("new".to_string())),
            input: Arc::new(Mutex::new(InputInjector::new(bounds))),
            input_dc: Arc::new(Mutex::new(None)),
            focus_probe: Arc::new(Mutex::new(None)),
        };

        // Fast ICE gathering trigger
        let ice_ready_notify = Arc::new(Notify::new());
        {
            let notify = Arc::clone(&ice_ready_notify);
            pc.on_ice_candidate(Box::new(move |cand: Option<RTCIceCandidate>| {
                let notify = Arc::clone(&notify);
                Box::pin(async move {
                    if let Some(c) = cand {
                        let is_target = if has_turn {
                            c.typ == RTCIceCandidateType::Relay
                        } else if has_stun {
                            c.typ == RTCIceCandidateType::Srflx
                        } else {
                            c.typ == RTCIceCandidateType::Host
                        };
                        if is_target {
                            notify.notify_one();
                        }
                    } else {
                        notify.notify_one();
                    }
                })
            }));
        }

        // Connection & ICE state callbacks
        {
            let st = state.clone();
            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                let name = match s {
                    RTCPeerConnectionState::New => "new",
                    RTCPeerConnectionState::Connecting => "connecting",
                    RTCPeerConnectionState::Connected => "connected",
                    RTCPeerConnectionState::Disconnected => "disconnected",
                    RTCPeerConnectionState::Failed => "failed",
                    RTCPeerConnectionState::Closed => "closed",
                    _ => "unknown",
                };
                if let Ok(mut g) = st.conn_state.lock() {
                    *g = name.to_string();
                }
                if s == RTCPeerConnectionState::Connected {
                    if st.connected_at_ms.load(Ordering::Relaxed) == 0 {
                        st.connected_at_ms.store(now_epoch_ms(), Ordering::Release);
                    }
                    st.disconnected_since_ms.store(0, Ordering::Release);
                    st.force_keyframe.store(true, Ordering::Release);
                    let (lock, cv) = &*st.connected_signal;
                    if let Ok(mut ready) = lock.lock() {
                        *ready = true;
                        cv.notify_all();
                    }
                } else if s == RTCPeerConnectionState::Disconnected {
                    set_timestamp_once(&st.disconnected_since_ms);
                    if let Ok(mut inp) = st.input.lock() {
                        inp.release_all();
                    }
                } else if matches!(
                    s,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
                ) {
                    st.closed.store(true, Ordering::Release);
                    let (lock, cv) = &*st.connected_signal;
                    if let Ok(mut ready) = lock.lock() {
                        *ready = true;
                        cv.notify_all();
                    }
                    if let Ok(mut inp) = st.input.lock() {
                        inp.release_all();
                    }
                }
                Box::pin(async {})
            }));
        }
        {
            let st = state.clone();
            pc.on_ice_connection_state_change(Box::new(move |s: RTCIceConnectionState| {
                let name = match s {
                    RTCIceConnectionState::New => "new",
                    RTCIceConnectionState::Checking => "checking",
                    RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => {
                        "connected"
                    }
                    RTCIceConnectionState::Disconnected => "disconnected",
                    RTCIceConnectionState::Failed => "failed",
                    RTCIceConnectionState::Closed => "closed",
                    _ => "unknown",
                };
                if let Ok(mut g) = st.ice_state.lock() {
                    *g = name.to_string();
                }
                if matches!(
                    s,
                    RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
                ) {
                    set_timestamp_once(&st.ice_connected_ms);
                }
                Box::pin(async {})
            }));
        }

        // UIA TextFocusProbe -> emits 0x17 over "input" DataChannel
        {
            let st = state.clone();
            let rt_h = tokio::runtime::Handle::current();
            let probe = Arc::new(TextFocusProbe::start(move |frame| {
                if st.closed.load(Ordering::Acquire) {
                    return;
                }
                if let Ok(Some(dc)) = st.input_dc.lock().map(|g| g.clone()) {
                    let bytes = Bytes::copy_from_slice(&frame);
                    rt_h.spawn(async move {
                        let _ = dc.send(&bytes).await;
                    });
                }
            }));
            if let Ok(mut g) = state.focus_probe.lock() {
                *g = Some(probe);
            }
        }

        // DataChannel handler ("input", "mouse")
        {
            let st = state.clone();
            pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
                let st2 = st.clone();
                Box::pin(async move {
                    let label = dc.label().to_string();
                    if label == "input" {
                        if let Ok(mut g) = st2.input_dc.lock() {
                            *g = Some(Arc::clone(&dc));
                        }
                        let st_open = st2.clone();
                        let dc_open = Arc::clone(&dc);
                        dc.on_open(Box::new(move || {
                            let st3 = st_open.clone();
                            let dc3 = Arc::clone(&dc_open);
                            Box::pin(async move {
                                let embedded = if st3.show_cursor.load(Ordering::Acquire) {
                                    1u8
                                } else {
                                    0u8
                                };
                                let _ = dc3.send(&Bytes::copy_from_slice(&[0x10, embedded])).await;
                            })
                        }));
                    }

                    let st_msg = st2.clone();
                    let dc_msg = Arc::clone(&dc);
                    let last_kf_ms = Arc::new(AtomicU64::new(0));
                    dc.on_message(Box::new(move |msg: DataChannelMessage| {
                        let st_m = st_msg.clone();
                        let dc_m = Arc::clone(&dc_msg);
                        let kf_ts = Arc::clone(&last_kf_ms);
                        Box::pin(async move {
                            if st_m.closed.load(Ordering::Acquire) {
                                return;
                            }
                            if !msg.is_string {
                                if !st_m.allow_input.load(Ordering::Acquire) {
                                    st_m.input_events_rejected.fetch_add(1, Ordering::Relaxed);
                                    return;
                                }
                                let trigger_focus = (msg.data.len() == 11
                                    && msg.data[0] == 0x03
                                    && msg.data[2] == 0)
                                    || (msg.data.len() == 20
                                        && msg.data[0] == 0x09
                                        && (msg.data[1] & 0x03) == 0x03);
                                let accepted = st_m
                                    .input
                                    .lock()
                                    .map(|mut inp| inp.handle_binary(&msg.data))
                                    .unwrap_or(false);
                                if accepted {
                                    st_m.input_events_accepted.fetch_add(1, Ordering::Relaxed);
                                } else {
                                    st_m.input_events_rejected.fetch_add(1, Ordering::Relaxed);
                                }
                                if accepted && trigger_focus {
                                    if let Ok(Some(probe)) =
                                        st_m.focus_probe.lock().map(|g| g.clone())
                                    {
                                        if let Ok(d) = st_m.display.lock() {
                                            probe.request(d.bounds);
                                        }
                                    }
                                }
                                return;
                            }
                            if let Ok(text) = std::str::from_utf8(&msg.data) {
                                match text {
                                    "request-keyframe" => {
                                        let now = now_epoch_ms();
                                        let prev = kf_ts.load(Ordering::Relaxed);
                                        if now.saturating_sub(prev) >= 300 {
                                            kf_ts.store(now, Ordering::Relaxed);
                                            st_m.force_keyframe.store(true, Ordering::Release);
                                        }
                                    }
                                    "sas" => {
                                        if !st_m.allow_input.load(Ordering::Acquire) {
                                            return;
                                        }
                                        let _ = dc_m.send(&Bytes::from_static(&[0x14, 0])).await;
                                    }
                                    "video-ready" => {
                                        st_m.client_video_ready.store(true, Ordering::Release);
                                    }
                                    _ => {}
                                }
                            }
                        })
                    }));
                })
            }));
        }

        // Video TrackLocalStaticRTP for direct RFC 6184 / 7798 + playout-delay: 0
        let video_mime = match selected_codec {
            VideoCodec::H264 => MIME_TYPE_H264.to_owned(),
            VideoCodec::H265 => MIME_TYPE_HEVC.to_owned(),
        };
        let video_track = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: video_mime,
                ..Default::default()
            },
            "video".to_owned(),
            "sunday-stream".to_owned(),
        ));
        let video_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("add video track: {e}"))?;

        let rtx_history = Arc::new(Mutex::new(RtpSendHistory::new()));
        let bwe = Arc::new(Mutex::new(DelayBasedBwe::new(start_bps, clamped_max_bps)));
        let twcc_seq = Arc::new(AtomicU32::new(1));
        let bwe_epoch = Instant::now();

        // RTCP feedback reader: PLI, FIR, NACK/RTX, TWCC delay-BWE, REMB, ReceiverReport + BWE hysteresis
        {
            let st = state.clone();
            let rtx_hist = Arc::clone(&rtx_history);
            let bwe_ctl = Arc::clone(&bwe);
            let twcc_seq_rtx = Arc::clone(&twcc_seq);
            let vt_rtx = Arc::clone(&video_track);
            tokio::spawn(async move {
                let mut down_since: Option<Instant> = None;
                let mut up_since: Option<Instant> = None;
                let mut last_rtcp_kf: Option<Instant> = None;
                while !st.closed.load(Ordering::Acquire) {
                    match video_sender.read_rtcp().await {
                        Ok((pkts, _)) => {
                            let now = Instant::now();
                            let mut bwe_updated = false;
                            for pkt in pkts {
                                let any = pkt.as_any();
                                if any.is::<PictureLossIndication>() || any.is::<FullIntraRequest>()
                                {
                                    let allow_kf = last_rtcp_kf
                                        .map(|t| {
                                            now.saturating_duration_since(t)
                                                >= KEYFRAME_MIN_INTERVAL
                                        })
                                        .unwrap_or(true);
                                    if allow_kf {
                                        last_rtcp_kf = Some(now);
                                        st.force_keyframe.store(true, Ordering::Release);
                                    }
                                } else if let Some(nack) = any.downcast_ref::<TransportLayerNack>()
                                {
                                    st.nack_count.fetch_add(1, Ordering::Relaxed);
                                    let mut seqs = Vec::new();
                                    for pair in &nack.nacks {
                                        seqs.extend(*pair);
                                    }
                                    let rtt =
                                        f64::from_bits(st.rtt_ms_bits.load(Ordering::Relaxed));
                                    let plan = rtx_hist
                                        .lock()
                                        .map(|mut h| h.collect_nack_retransmits(&seqs, now, rtt))
                                        .unwrap_or_default();
                                    if !plan.packets.is_empty() {
                                        let loss = f64::from_bits(
                                            st.loss_rate_bits.load(Ordering::Relaxed),
                                        );
                                        let pd = adaptive_playout_delay(rtt, loss);
                                        for rtx_pkt in plan.packets {
                                            if st.closed.load(Ordering::Acquire) {
                                                break;
                                            }
                                            let tseq =
                                                twcc_seq_rtx.fetch_add(1, Ordering::Relaxed) as u16;
                                            let exts = [
                                                HeaderExtension::PlayoutDelay(pd),
                                                HeaderExtension::TransportCc(
                                                    TransportCcExtension {
                                                        transport_sequence: tseq,
                                                    },
                                                ),
                                            ];
                                            let send_us = now
                                                .saturating_duration_since(bwe_epoch)
                                                .as_micros()
                                                as i64;
                                            if let Ok(mut b) = bwe_ctl.lock() {
                                                b.record_sent(
                                                    tseq,
                                                    send_us,
                                                    rtx_pkt.payload.len() + 12,
                                                );
                                            }
                                            if vt_rtx
                                                .write_rtp_with_extensions(&rtx_pkt, &exts)
                                                .await
                                                .is_ok()
                                            {
                                                st.rtx_packets_sent.fetch_add(1, Ordering::Relaxed);
                                            }
                                        }
                                    } else if plan.missing_count > 0 {
                                        let allow_kf = last_rtcp_kf
                                            .map(|t| {
                                                now.saturating_duration_since(t)
                                                    >= KEYFRAME_MIN_INTERVAL
                                            })
                                            .unwrap_or(true);
                                        if allow_kf {
                                            last_rtcp_kf = Some(now);
                                            st.force_keyframe.store(true, Ordering::Release);
                                        }
                                    }
                                } else if let Some(tcc) = any.downcast_ref::<TransportLayerCc>() {
                                    st.twcc_feedback_count.fetch_add(1, Ordering::Relaxed);
                                    let max_cap = st.max_bitrate_bps.load(Ordering::Relaxed);
                                    if let Ok(mut b) = bwe_ctl.lock() {
                                        b.set_max_bitrate(max_cap);
                                        if let Some(next_bps) = b.on_twcc_feedback(tcc, now) {
                                            st.target_bps.store(next_bps, Ordering::Release);
                                            bwe_updated = true;
                                        }
                                    }
                                } else if let Some(remb) =
                                    any.downcast_ref::<ReceiverEstimatedMaximumBitrate>()
                                {
                                    let max_cap = st.max_bitrate_bps.load(Ordering::Relaxed);
                                    if let Ok(mut b) = bwe_ctl.lock() {
                                        b.set_max_bitrate(max_cap);
                                        if let Some(next_bps) = b.on_remb(remb.bitrate as u32) {
                                            st.target_bps.store(next_bps, Ordering::Release);
                                            bwe_updated = true;
                                        }
                                    }
                                } else if let Some(rr) = any.downcast_ref::<ReceiverReport>() {
                                    if let Some(rep) = rr.reports.first() {
                                        let loss = (rep.fraction_lost as f64) / 256.0;
                                        st.loss_rate_bits.store(loss.to_bits(), Ordering::Release);

                                        if rep.last_sender_report != 0 && rep.delay != 0 {
                                            let now_c = ntp_compact_now();
                                            let diff = now_c.wrapping_sub(rep.last_sender_report);
                                            let rtt_c = diff.saturating_sub(rep.delay);
                                            let rtt_ms = ((rtt_c as f64) / 65536.0) * 1000.0;
                                            if rtt_ms.is_finite() && (0.0..5000.0).contains(&rtt_ms)
                                            {
                                                st.rtt_ms_bits
                                                    .store(rtt_ms.to_bits(), Ordering::Release);
                                            }
                                        }

                                        let max_cap = st.max_bitrate_bps.load(Ordering::Relaxed);
                                        if let Ok(mut b) = bwe_ctl.lock() {
                                            b.set_max_bitrate(max_cap);
                                            let next_bps = b.on_rr_loss(loss, now);
                                            st.target_bps.store(next_bps, Ordering::Release);
                                        }
                                        bwe_updated = true;
                                    }
                                }
                            }
                            if bwe_updated {
                                evaluate_bwe_hysteresis(&st, &mut down_since, &mut up_since);
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        let audio_track_holder = Arc::new(Mutex::new(None));
        let audio_loopback_holder = Arc::new(Mutex::new(None));

        let remote_offer = RTCSessionDescription::offer(offer_sdp)
            .map_err(|e| format!("Invalid SDP offer: {e}"))?;
        let offer_has_audio = remote_offer.sdp.contains("m=audio");

        if audio && offer_has_audio {
            Self::attach_audio_internal(&pc, &state, &audio_track_holder, &audio_loopback_holder)
                .await?;
        }

        pc.set_remote_description(remote_offer)
            .await
            .map_err(|e| format!("set_remote_description: {e}"))?;
        let answer = pc
            .create_answer(None)
            .await
            .map_err(|e| format!("create_answer: {e}"))?;
        let mut gather_complete = pc.gathering_complete_promise().await;
        pc.set_local_description(answer)
            .await
            .map_err(|e| format!("set_local_description: {e}"))?;

        // 1-slot latest-frame RTP forwarder (zero multi-frame bufferbloat)
        let frame_slot = Arc::new(LatestFrameSlot::new());
        {
            let st = state.clone();
            let slot = Arc::clone(&frame_slot);
            let vt = Arc::clone(&video_track);
            let rtx_hist = Arc::clone(&rtx_history);
            let bwe_ctl = Arc::clone(&bwe);
            let twcc_seq_fwd = Arc::clone(&twcc_seq);
            tokio::spawn(async move {
                let mut seq: u16 = 1;
                while let Some((annex_b, rtp_ts_90k)) = slot.take().await {
                    if st.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let rtt = f64::from_bits(st.rtt_ms_bits.load(Ordering::Relaxed));
                    let loss = f64::from_bits(st.loss_rate_bits.load(Ordering::Relaxed));
                    let pd = adaptive_playout_delay(rtt, loss);
                    let pkts = packetize_annex_b(selected_codec, &annex_b, rtp_ts_90k, &mut seq);
                    for pkt in pkts {
                        if st.closed.load(Ordering::Acquire) {
                            break;
                        }
                        let now = Instant::now();
                        let tseq = twcc_seq_fwd.fetch_add(1, Ordering::Relaxed) as u16;
                        let exts = [
                            HeaderExtension::PlayoutDelay(pd),
                            HeaderExtension::TransportCc(TransportCcExtension {
                                transport_sequence: tseq,
                            }),
                        ];
                        let send_us = now.saturating_duration_since(bwe_epoch).as_micros() as i64;
                        if let Ok(mut h) = rtx_hist.lock() {
                            h.record(pkt.clone(), now);
                        }
                        if let Ok(mut b) = bwe_ctl.lock() {
                            b.record_sent(tseq, send_us, pkt.payload.len() + 12);
                        }
                        if vt.write_rtp_with_extensions(&pkt, &exts).await.is_ok() {
                            set_timestamp_once(&st.first_rtp_sent_ms);
                        }
                    }
                }
            });
        }

        // Pre-warm DXGI + D3D11 + Media Foundation concurrently with ICE gathering
        let st_vid = state.clone();
        let slot_vid = Arc::clone(&frame_slot);
        let rt_vid = tokio::runtime::Handle::current();
        let vid_handle = std::thread::Builder::new()
            .name(format!("sunday-vid-{}", &id[..id.len().min(8)]))
            .spawn(move || run_video_loop(st_vid, slot_vid, selected_codec, rt_vid))
            .map_err(|e| format!("spawn video thread: {e}"))?;

        let (settle_ms, max_gather_ms) = if has_turn {
            (30u64, 800u64)
        } else if has_stun {
            (30u64, 500u64)
        } else {
            (20u64, 250u64)
        };

        // Fast ICE gathering: complete shortly after target candidate arrives, or at cap
        tokio::select! {
            _ = gather_complete.recv() => {}
            _ = ice_ready_notify.notified() => {
                tokio::time::sleep(Duration::from_millis(settle_ms)).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(max_gather_ms)) => {}
        }

        let local_sdp = pc
            .local_description()
            .await
            .ok_or("Missing local description")?
            .sdp;
        set_timestamp_once(&state.answer_created_ms);

        let sess = Arc::new(Self {
            id,
            pc,
            state,
            created_at: Instant::now(),
            audio_track: audio_track_holder,
            audio_loopback: audio_loopback_holder,
            video_thread: Mutex::new(Some(vid_handle)),
            frame_slot,
        });
        Ok((sess, local_sdp))
    }

    async fn attach_audio_internal(
        pc: &Arc<RTCPeerConnection>,
        state: &SharedState,
        track_holder: &Arc<Mutex<Option<Arc<TrackLocalStaticSample>>>>,
        loopback_holder: &Arc<Mutex<Option<AudioLoopback>>>,
    ) -> Result<(), String> {
        if track_holder.lock().map(|g| g.is_some()).unwrap_or(false) {
            return Ok(());
        }
        let audio_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000,
                channels: 2,
                ..Default::default()
            },
            "audio".to_owned(),
            "sunday-stream".to_owned(),
        ));
        let _sender = pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("add audio track: {e}"))?;
        if let Ok(mut g) = track_holder.lock() {
            *g = Some(Arc::clone(&audio_track));
        }

        let (a_tx, mut a_rx) = mpsc::channel::<Bytes>(32);
        let st = state.clone();
        let at = Arc::clone(&audio_track);
        tokio::spawn(async move {
            while let Some(pkt) = a_rx.recv().await {
                if st.closed.load(Ordering::Acquire) {
                    break;
                }
                let sample = Sample {
                    data: pkt,
                    duration: Duration::from_millis(20),
                    ..Default::default()
                };
                let _ = at.write_sample(&sample).await;
            }
        });

        let lb = AudioLoopback::start(a_tx);
        if let Ok(mut g) = loopback_holder.lock() {
            *g = Some(lb);
        }
        Ok(())
    }

    pub async fn add_ice_candidate(
        &self,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    ) -> Result<bool, String> {
        let trimmed = candidate.trim();
        if trimmed.is_empty() || is_mdns_candidate(trimmed) {
            return Ok(false);
        }
        self.pc
            .add_ice_candidate(RTCIceCandidateInit {
                candidate: trimmed.to_string(),
                sdp_mid,
                sdp_mline_index,
                username_fragment: None,
            })
            .await
            .map_err(|e| format!("add_ice_candidate: {e}"))?;
        Ok(true)
    }

    pub async fn renegotiate_offer(
        &self,
        offer_sdp: String,
        audio: bool,
    ) -> Result<String, String> {
        let remote_offer = RTCSessionDescription::offer(offer_sdp)
            .map_err(|e| format!("Invalid SDP offer: {e}"))?;
        if audio && remote_offer.sdp.contains("m=audio") {
            Self::attach_audio_internal(
                &self.pc,
                &self.state,
                &self.audio_track,
                &self.audio_loopback,
            )
            .await?;
        }
        self.pc
            .set_remote_description(remote_offer)
            .await
            .map_err(|e| format!("renegotiate set_remote_description: {e}"))?;
        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(|e| format!("renegotiate create_answer: {e}"))?;
        let mut gather_complete = self.pc.gathering_complete_promise().await;
        self.pc
            .set_local_description(answer)
            .await
            .map_err(|e| format!("renegotiate set_local_description: {e}"))?;
        let _ = tokio::time::timeout(Duration::from_millis(400), gather_complete.recv()).await;
        let local_sdp = self
            .pc
            .local_description()
            .await
            .ok_or("Missing local description")?
            .sdp;
        self.state.force_keyframe.store(true, Ordering::Release);
        Ok(local_sdp)
    }

    pub fn update_stream(
        &self,
        fps: Option<i32>,
        bitrate_bps: Option<u32>,
        show_cursor: Option<bool>,
        allow_input: Option<bool>,
        max_size: Option<(i32, i32)>,
    ) {
        if let Some(f) = fps {
            self.state.fps.store(f, Ordering::Release);
        }
        if let Some(bps) = bitrate_bps {
            let clamped = bps.clamp(300_000, 50_000_000);
            self.state.max_bitrate_bps.store(clamped, Ordering::Release);
            let cur = self.state.target_bps.load(Ordering::Relaxed);
            if cur > clamped {
                self.state.target_bps.store(clamped, Ordering::Release);
            }
        }
        if let Some(sc) = show_cursor {
            self.state.show_cursor.store(sc, Ordering::Release);
        }
        if let Some(ai) = allow_input {
            let prev = self.state.allow_input.swap(ai, Ordering::AcqRel);
            if prev && !ai {
                if let Ok(mut inp) = self.state.input.lock() {
                    inp.release_all();
                }
            }
        }
        if let Some((mw, mh)) = max_size {
            self.state.max_width.store(mw, Ordering::Release);
            self.state.max_height.store(mh, Ordering::Release);
            self.state.force_keyframe.store(true, Ordering::Release);
        }
    }

    pub fn switch_display(
        &self,
        display: DisplayInfo,
        fps: Option<i32>,
        bitrate_bps: Option<u32>,
        show_cursor: Option<bool>,
    ) {
        let bounds = display.bounds;
        if let Ok(mut g) = self.state.display.lock() {
            *g = display;
        }
        if let Ok(mut inp) = self.state.input.lock() {
            inp.release_all();
            inp.set_bounds(bounds);
        }
        if let Ok(Some(probe)) = self.state.focus_probe.lock().map(|g| g.clone()) {
            probe.cancel();
        }
        self.state.bwe_scale_tier.store(0, Ordering::Release);
        self.update_stream(fps, bitrate_bps, show_cursor, None, None);
        self.state.force_keyframe.store(true, Ordering::Release);
    }

    pub fn diagnostics(&self) -> SessionDiag {
        let display_id = self
            .state
            .display
            .lock()
            .map(|d| d.id.clone())
            .unwrap_or_default();
        let conn_state = self
            .state
            .conn_state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "new".into());
        let ice_state = self
            .state
            .ice_state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "new".into());
        let encoder = self
            .state
            .encoder_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let capture = self
            .state
            .capture_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let color_convert = self
            .state
            .color_convert_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let error = self
            .state
            .error_msg
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let w = self.state.width.load(Ordering::Relaxed);
        let h = self.state.height.load(Ordering::Relaxed);
        let fps = self.state.fps.load(Ordering::Relaxed);
        let frames_encoded = self.state.frames_encoded.load(Ordering::Relaxed);
        let total_encode_time =
            f64::from_bits(self.state.encode_seconds_bits.load(Ordering::Relaxed));
        let power_efficient_encoder = !encoder.is_empty() && encoder.ends_with("_mf_hardware");
        let audio_restarts = self
            .audio_loopback
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.restart_count()))
            .unwrap_or(0);
        let disc_since = self.state.disconnected_since_ms.load(Ordering::Relaxed);
        let disconnected_for_ms = if disc_since > 0 {
            now_epoch_ms().saturating_sub(disc_since)
        } else {
            0
        };

        SessionDiag {
            id: self.id.clone(),
            display_id,
            direct: true,
            connection_state: conn_state,
            ice_state,
            width: w,
            height: h,
            fps,
            frames_encoded,
            hdr: false,
            connected_at_ms: self.state.connected_at_ms.load(Ordering::Relaxed),
            timings: SessionTimings {
                offer_received_ms: self.state.offer_received_ms.load(Ordering::Relaxed),
                answer_created_ms: self.state.answer_created_ms.load(Ordering::Relaxed),
                ice_connected_ms: self.state.ice_connected_ms.load(Ordering::Relaxed),
                dtls_connected_ms: self.state.connected_at_ms.load(Ordering::Relaxed),
                first_frame_encoded_ms: self.state.first_frame_encoded_ms.load(Ordering::Relaxed),
                first_rtp_sent_ms: self.state.first_rtp_sent_ms.load(Ordering::Relaxed),
            },
            bwe_target_bps: self.state.target_bps.load(Ordering::Relaxed),
            rtt_ms: f64::from_bits(self.state.rtt_ms_bits.load(Ordering::Relaxed)),
            loss_rate: f64::from_bits(self.state.loss_rate_bits.load(Ordering::Relaxed)),
            nack_count: self.state.nack_count.load(Ordering::Relaxed),
            rtx_packets_sent: self.state.rtx_packets_sent.load(Ordering::Relaxed),
            twcc_feedback_count: self.state.twcc_feedback_count.load(Ordering::Relaxed),
            slab_drops: self.state.slab_drops.load(Ordering::Relaxed),
            audio_restarts,
            input_events_accepted: self.state.input_events_accepted.load(Ordering::Relaxed),
            input_events_rejected: self.state.input_events_rejected.load(Ordering::Relaxed),
            disconnected_for_ms,
            allow_input: self.state.allow_input.load(Ordering::Acquire),
            bwe_scale_tier: self.state.bwe_scale_tier.load(Ordering::Relaxed),
            encoder_implementation: encoder.clone(),
            power_efficient_encoder,
            frame_width: w,
            frame_height: h,
            frames_per_second: fps,
            total_encode_time,
            encoder,
            capture,
            color_convert,
            error,
            error_code: String::new(),
        }
    }

    pub fn expired(&self) -> bool {
        let closed = self.state.closed.load(Ordering::Acquire);
        let connected_at_ms = self.state.connected_at_ms.load(Ordering::Relaxed);
        let disc_since = self.state.disconnected_since_ms.load(Ordering::Relaxed);
        let disconnected_for_ms = if disc_since > 0 {
            now_epoch_ms().saturating_sub(disc_since)
        } else {
            0
        };
        is_session_expired(
            closed,
            connected_at_ms,
            self.created_at.elapsed().as_secs(),
            disconnected_for_ms,
        )
    }

    pub async fn close(&self) {
        self.state.closed.store(true, Ordering::Release);
        self.frame_slot.close();
        if let Ok(mut fp) = self.state.focus_probe.lock() {
            fp.take();
        }
        if let Ok(mut lb) = self.audio_loopback.lock() {
            if let Some(mut a) = lb.take() {
                a.stop();
            }
        }
        if let Ok(mut inp) = self.state.input.lock() {
            inp.release_all();
        }
        let _ = self.pc.close().await;
        if let Ok(mut vh) = self.video_thread.lock() {
            if let Some(h) = vh.take() {
                let _ = h.join();
            }
        }
    }
}

fn is_session_expired(
    closed: bool,
    connected_at_ms: u64,
    elapsed_since_create_s: u64,
    disconnected_for_ms: u64,
) -> bool {
    closed || (connected_at_ms == 0 && elapsed_since_create_s > 40) || disconnected_for_ms > 30_000
}

fn compute_initial_bitrate_bps(max_bitrate_bps: u32) -> (u32, u32) {
    let clamped_max = max_bitrate_bps.clamp(300_000, 50_000_000);
    let start_bps = clamped_max.min(25_000_000);
    (clamped_max, start_bps)
}

fn evaluate_bwe_hysteresis(
    st: &SharedState,
    down_since: &mut Option<Instant>,
    up_since: &mut Option<Instant>,
) {
    let tier = st.bwe_scale_tier.load(Ordering::Relaxed);
    let bps = st.target_bps.load(Ordering::Relaxed);
    let loss = f64::from_bits(st.loss_rate_bits.load(Ordering::Relaxed));
    let active_motion = st.active_motion.load(Ordering::Acquire);
    if let Some(next_tier) = evaluate_bwe_hysteresis_at(
        tier,
        bps,
        loss,
        active_motion,
        Instant::now(),
        down_since,
        up_since,
    ) {
        st.bwe_scale_tier.store(next_tier, Ordering::Release);
        st.force_keyframe.store(true, Ordering::Release);
    }
}

fn compute_target_size(
    native_w: i32,
    native_h: i32,
    max_w: i32,
    max_h: i32,
    tier: i32,
) -> (i32, i32) {
    let tier_box = match tier {
        1 => Some((1920, 1080)),
        2 => Some((1280, 720)),
        3 => Some((960, 540)),
        _ => None,
    };
    let (cap_w, cap_h) = match (max_w > 0 && max_h > 0, tier_box) {
        (true, Some((tw, th))) => (max_w.min(tw), max_h.min(th)),
        (true, None) => (max_w, max_h),
        (false, Some((tw, th))) => (tw, th),
        (false, None) => (0, 0),
    };

    let mut w = (native_w & !1).max(2);
    let mut h = (native_h & !1).max(2);
    if cap_w > 0 && cap_h > 0 && (w > cap_w || h > cap_h) {
        let scale = (cap_w as f64 / w as f64).min(cap_h as f64 / h as f64);
        w = (((w as f64 * scale).floor() as i32) & !1).max(320);
        h = (((h as f64 * scale).floor() as i32) & !1).max(180);
    }
    (w, h)
}

fn run_video_loop(
    state: SharedState,
    frame_slot: Arc<LatestFrameSlot>,
    codec: VideoCodec,
    rt_handle: tokio::runtime::Handle,
) {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe {
        let _ = timeBeginPeriod(1);
        let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    struct ThreadGuard(bool);
    impl Drop for ThreadGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
                let _ = timeEndPeriod(1);
                if self.0 {
                    CoUninitialize();
                }
            }
        }
    }
    let _guard = ThreadGuard(com_hr.is_ok());

    let init_display = match state.display.lock() {
        Ok(d) => d.clone(),
        Err(_) => return,
    };
    let mut current_display_id = init_display.id.clone();
    let mut capturer = match DesktopCapturer::new(&init_display) {
        Ok(c) => c,
        Err(e) => {
            if let Ok(mut err) = state.error_msg.lock() {
                *err = e;
            }
            return;
        }
    };
    if let Ok(mut cap_name) = state.capture_name.lock() {
        *cap_name = capturer.capture_mode().to_string();
    }

    let mut gpu_conv: Option<GpuNv12Converter> = None;
    let mut gpu_enc: Option<MfGpuAsyncEncoder> = None;
    let mut cpu_enc: Option<OpenH264Backend> = None;
    let mut gpu_enc_failed = false;

    let mut raw_bgra = Vec::new();
    let mut scaled_bgra = Vec::new();
    let mut raw_w = init_display.bounds.width();
    let mut raw_h = init_display.bounds.height();
    let mut last_gpu_tex = None;
    let mut last_sent = Instant::now() - Duration::from_secs(1);
    let mut settle_remaining = 0usize;
    let mut last_cursor_shape = "default";
    let start_epoch = Instant::now();
    let mut motion_window_start = Instant::now();
    let mut motion_changed_frames = 0u32;

    // Pre-warm GPU converter & encoder immediately before DTLS finishes
    if let Some(dev) = capturer.d3d11_device().cloned() {
        let fps = state.fps.load(Ordering::Relaxed).clamp(1, 120);
        let max_w = state.max_width.load(Ordering::Relaxed);
        let max_h = state.max_height.load(Ordering::Relaxed);
        let (tw, th) = compute_target_size(raw_w, raw_h, max_w, max_h, 0);
        let bps = state.target_bps.load(Ordering::Relaxed);
        match GpuNv12Converter::new(&dev, raw_w as u32, raw_h as u32, tw as u32, th as u32) {
            Ok(conv) => {
                gpu_conv = Some(conv);
                if let Ok(mut cc) = state.color_convert_name.lock() {
                    *cc = "d3d11_video_processor".to_string();
                }
            }
            Err(e) => {
                if let Ok(mut err) = state.error_msg.lock() {
                    *err = e;
                }
            }
        }
        match MfGpuAsyncEncoder::try_new(&dev, capturer.vendor_id(), codec, tw, th, fps, bps) {
            Ok(enc) => {
                if let Ok(mut en) = state.encoder_name.lock() {
                    *en = enc.name().to_string();
                }
                state.width.store(tw, Ordering::Relaxed);
                state.height.store(th, Ordering::Relaxed);
                gpu_enc = Some(enc);
            }
            Err(e) => {
                if let Ok(mut err) = state.error_msg.lock() {
                    *err = e;
                }
                gpu_enc_failed = true;
            }
        }
    }

    // Pre-seed one initial desktop frame during ICE/DTLS so static desktops render immediately.
    if !state.closed.load(Ordering::Acquire) {
        let show_cursor = state.show_cursor.load(Ordering::Acquire);
        match capturer.capture_frame(16, show_cursor, &mut raw_bgra) {
            Ok(CaptureOutcome::GpuFrame {
                texture,
                width,
                height,
            }) => {
                raw_w = width;
                raw_h = height;
                last_gpu_tex = Some(texture);
            }
            Ok(CaptureOutcome::CpuFrame { width, height }) => {
                raw_w = width;
                raw_h = height;
                last_gpu_tex = None;
            }
            _ => {
                if last_gpu_tex.is_none() && raw_bgra.is_empty() {
                    if let Ok((w, h)) = capturer.capture_gdi_seed(show_cursor, &mut raw_bgra) {
                        raw_w = w;
                        raw_h = h;
                    }
                }
            }
        }
    }

    // Wait on Condvar for DTLS connection (< 1ms wake latency).
    {
        let (lock, cv) = &*state.connected_signal;
        if let Ok(mut ready) = lock.lock() {
            while !*ready
                && !state.closed.load(Ordering::Acquire)
                && state.connected_at_ms.load(Ordering::Acquire) == 0
            {
                let (g, _) = cv
                    .wait_timeout(ready, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                ready = g;
            }
        }
    }

    while !state.closed.load(Ordering::Acquire) {
        if state.connected_at_ms.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }

        if let Ok(d) = state.display.lock() {
            if d.id != current_display_id {
                let next = d.clone();
                drop(d);
                if capturer.switch_display(&next).is_ok() {
                    current_display_id = next.id;
                    raw_bgra.clear();
                    last_gpu_tex = None;
                    gpu_conv = None;
                    gpu_enc = None;
                    cpu_enc = None;
                    gpu_enc_failed = false;
                    state.force_keyframe.store(true, Ordering::Release);
                    if let Ok(mut cap_name) = state.capture_name.lock() {
                        *cap_name = capturer.capture_mode().to_string();
                    }
                }
            }
        }

        let fps = state.fps.load(Ordering::Relaxed).clamp(1, 120);
        let frame_interval = Duration::from_micros(1_000_000 / fps as u64);
        let loop_start = Instant::now();
        let show_cursor = state.show_cursor.load(Ordering::Acquire);

        let shape = poll_cursor_shape();
        if shape != last_cursor_shape {
            last_cursor_shape = shape;
            if let Ok(Some(dc)) = state.input_dc.lock().map(|g| g.clone()) {
                let mut pkt = Vec::with_capacity(2 + shape.len());
                pkt.push(0x11);
                pkt.push(shape.len() as u8);
                pkt.extend_from_slice(shape.as_bytes());
                rt_handle.spawn(async move {
                    let _ = dc.send(&Bytes::from(pkt)).await;
                });
            }
        }

        let timeout_ms = if last_gpu_tex.is_none() && raw_bgra.is_empty() {
            40
        } else {
            4
        };
        let changed = match capturer.capture_frame(timeout_ms, show_cursor, &mut raw_bgra) {
            Ok(CaptureOutcome::GpuFrame {
                texture,
                width,
                height,
            }) => {
                raw_w = width;
                raw_h = height;
                last_gpu_tex = Some(texture);
                settle_remaining = 6;
                true
            }
            Ok(CaptureOutcome::CpuFrame { width, height }) => {
                raw_w = width;
                raw_h = height;
                last_gpu_tex = None;
                settle_remaining = 6;
                true
            }
            Ok(CaptureOutcome::Unchanged) => {
                if last_gpu_tex.is_none() {
                    if let Some((tex, w, h)) = capturer.last_gpu_texture() {
                        raw_w = w;
                        raw_h = h;
                        last_gpu_tex = Some(tex);
                    } else if raw_bgra.is_empty() {
                        if let Ok((w, h)) = capturer.capture_gdi_seed(show_cursor, &mut raw_bgra) {
                            raw_w = w;
                            raw_h = h;
                        }
                    }
                }
                false
            }
            Err(e) => {
                if let Ok(mut err) = state.error_msg.lock() {
                    *err = e;
                }
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
        };

        if changed {
            motion_changed_frames = motion_changed_frames.saturating_add(1);
        }
        if motion_window_start.elapsed() >= Duration::from_millis(500) {
            state
                .active_motion
                .store(motion_changed_frames >= 4, Ordering::Release);
            motion_changed_frames = 0;
            motion_window_start = Instant::now();
        }

        let still_ms = if settle_remaining > 0 {
            const SETTLE: [u64; 6] = [35, 50, 70, 95, 120, 150];
            SETTLE[(6 - settle_remaining).min(5)]
        } else {
            250
        };
        let kf = state.force_keyframe.load(Ordering::Acquire);
        let idle_due = last_sent.elapsed() >= Duration::from_millis(still_ms);

        let has_frame = last_gpu_tex.is_some() || !raw_bgra.is_empty();
        if has_frame && (changed || kf || idle_due) {
            let max_w = state.max_width.load(Ordering::Relaxed);
            let max_h = state.max_height.load(Ordering::Relaxed);
            let tier = state.bwe_scale_tier.load(Ordering::Relaxed);
            let (tw, th) = compute_target_size(raw_w, raw_h, max_w, max_h, tier);
            let bps = state.target_bps.load(Ordering::Relaxed);
            let force_kf = state.force_keyframe.swap(false, Ordering::AcqRel);
            let rtp_ts_90k = ((start_epoch.elapsed().as_micros() * 9) / 100) as u32;

            let mut encoded_pkt = None;

            // Fast zero-copy GPU path
            if !gpu_enc_failed {
                if let (Some(dev), Some(src_tex)) =
                    (capturer.d3d11_device().cloned(), last_gpu_tex.as_ref())
                {
                    if gpu_conv.is_none() {
                        if let Ok(conv) = GpuNv12Converter::new(
                            &dev,
                            raw_w as u32,
                            raw_h as u32,
                            tw as u32,
                            th as u32,
                        ) {
                            gpu_conv = Some(conv);
                            if let Ok(mut cc) = state.color_convert_name.lock() {
                                *cc = "d3d11_video_processor".to_string();
                            }
                        }
                    }
                    if gpu_enc.as_ref().is_none_or(|e| e.dimensions() != (tw, th)) {
                        match MfGpuAsyncEncoder::try_new(
                            &dev,
                            capturer.vendor_id(),
                            codec,
                            tw,
                            th,
                            fps,
                            bps,
                        ) {
                            Ok(enc) => {
                                if let Ok(mut en) = state.encoder_name.lock() {
                                    *en = enc.name().to_string();
                                }
                                state.width.store(tw, Ordering::Relaxed);
                                state.height.store(th, Ordering::Relaxed);
                                gpu_enc = Some(enc);
                            }
                            Err(_) => {
                                gpu_enc_failed = true;
                            }
                        }
                    }
                    if let (Some(conv), Some(enc)) = (gpu_conv.as_mut(), gpu_enc.as_mut()) {
                        enc.set_bitrate(bps);
                        match conv.convert(
                            src_tex,
                            raw_w as u32,
                            raw_h as u32,
                            tw as u32,
                            th as u32,
                        ) {
                            Ok(nv12_tex) => match enc.encode_gpu_nv12(&nv12_tex, force_kf) {
                                Ok(pkt) => encoded_pkt = pkt,
                                Err(e) => {
                                    if let Ok(mut err) = state.error_msg.lock() {
                                        *err = e;
                                    }
                                    gpu_enc = None;
                                    gpu_enc_failed = true;
                                    state.force_keyframe.store(true, Ordering::Release);
                                }
                            },
                            Err(e) => {
                                if let Ok(mut err) = state.error_msg.lock() {
                                    *err = e;
                                }
                                gpu_conv = None;
                                gpu_enc_failed = true;
                            }
                        }
                    }
                }
            }

            // Software OpenH264 fallback (only if GDI mode or GPU MFT unavailable)
            if encoded_pkt.is_none() && (last_gpu_tex.is_none() || gpu_enc_failed) {
                if raw_bgra.is_empty() {
                    if let (Some(dev), Some(ctx), Some(src_tex)) = (
                        capturer.d3d11_device(),
                        capturer.d3d11_context(),
                        last_gpu_tex.as_ref(),
                    ) {
                        let _ = unsafe {
                            readback_gpu_bgra(dev, ctx, src_tex, raw_w, raw_h, &mut raw_bgra)
                        };
                    }
                }
                if !raw_bgra.is_empty() {
                    if cpu_enc.as_ref().is_none_or(|e| e.dimensions() != (tw, th)) {
                        if let Ok(enc) = OpenH264Backend::new(tw, th, fps, bps) {
                            if let Ok(mut en) = state.encoder_name.lock() {
                                *en = enc.name().to_string();
                            }
                            if let Ok(mut cc) = state.color_convert_name.lock() {
                                *cc = "cpu_yuv420".to_string();
                            }
                            state.width.store(tw, Ordering::Relaxed);
                            state.height.store(th, Ordering::Relaxed);
                            cpu_enc = Some(enc);
                        }
                    }
                    if let Some(enc) = cpu_enc.as_mut() {
                        enc.set_bitrate(bps);
                        let src_slice = if tw == raw_w && th == raw_h {
                            &raw_bgra
                        } else {
                            scale_bgra_even(&raw_bgra, raw_w, raw_h, tw, th, &mut scaled_bgra);
                            &scaled_bgra
                        };
                        if let Ok(pkt) = enc.encode_bgra(src_slice, tw, th, force_kf) {
                            encoded_pkt = pkt;
                        }
                    }
                    if last_gpu_tex.is_some() {
                        raw_bgra.clear();
                    }
                }
            }

            if let Some(pkt) = encoded_pkt {
                set_timestamp_once(&state.first_frame_encoded_ms);
                last_sent = Instant::now();
                if !changed && settle_remaining > 0 {
                    settle_remaining -= 1;
                }
                state.frames_encoded.fetch_add(1, Ordering::Relaxed);
                let prev = f64::from_bits(state.encode_seconds_bits.load(Ordering::Relaxed));
                state
                    .encode_seconds_bits
                    .store((prev + pkt.encode_seconds).to_bits(), Ordering::Relaxed);
                let kf_encoded = is_keyframe(codec, &pkt.data);
                let outcome = frame_slot.push(pkt.data, rtp_ts_90k, kf_encoded);
                if outcome.dropped_count > 0 {
                    state
                        .slab_drops
                        .fetch_add(outcome.dropped_count, Ordering::Relaxed);
                }
                if outcome.request_keyframe {
                    state.force_keyframe.store(true, Ordering::Release);
                }
            }
        }

        let elapsed = loop_start.elapsed();
        if elapsed < frame_interval {
            std::thread::sleep(frame_interval - elapsed);
        }
    }
}

unsafe fn readback_gpu_bgra(
    dev: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ctx: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    w: i32,
    h: i32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut desc);
    desc.MipLevels = 1;
    desc.ArraySize = 1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging = None;
    dev.CreateTexture2D(&desc, None, Some(&mut staging))
        .map_err(|e| format!("{e}"))?;
    let staging = staging.ok_or("staging missing")?;
    ctx.CopyResource(&staging, tex);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|e| format!("{e}"))?;
    let row_bytes = (w as usize) * 4;
    out.resize(row_bytes * (h as usize), 0);
    let src_ptr = mapped.pData as *const u8;
    let pitch = mapped.RowPitch as usize;
    for y in 0..h as usize {
        std::ptr::copy_nonoverlapping(
            src_ptr.add(y * pitch),
            out.as_mut_ptr().add(y * row_bytes),
            row_bytes,
        );
    }
    ctx.Unmap(&staging, 0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn latest_frame_slot_normal_push_and_take() {
        let slot = LatestFrameSlot::new();
        let out = slot.push(vec![1, 2, 3], 9000, false);
        assert_eq!(out.dropped_count, 0);
        assert!(!out.request_keyframe);
        assert_eq!(slot.take().await, Some((vec![1, 2, 3], 9000)));
    }

    #[tokio::test]
    async fn latest_frame_slot_drops_broken_p_chain_until_keyframe() {
        let slot = LatestFrameSlot::new();

        // First P-frame queued
        let o1 = slot.push(vec![1], 100, false);
        assert_eq!(o1.dropped_count, 0);
        assert!(!o1.request_keyframe);

        // Second P-frame arrives before take -> breaks P-chain, requests keyframe
        let o2 = slot.push(vec![2], 200, false);
        assert_eq!(o2.dropped_count, 2);
        assert!(o2.request_keyframe);

        // Subsequent P-frame while awaiting keyframe is also suppressed
        let o3 = slot.push(vec![3], 300, false);
        assert_eq!(o3.dropped_count, 1);
        assert!(o3.request_keyframe);

        // Fresh keyframe clears awaiting_keyframe and is delivered
        let o4 = slot.push(vec![9, 9], 400, true);
        assert_eq!(o4.dropped_count, 0);
        assert!(!o4.request_keyframe);
        assert_eq!(slot.take().await, Some((vec![9, 9], 400)));
    }

    #[tokio::test]
    async fn latest_frame_slot_preserves_queued_keyframe_when_p_frame_arrives() {
        let slot = LatestFrameSlot::new();
        let o1 = slot.push(vec![7, 7], 100, true);
        assert!(!o1.request_keyframe);

        let o2 = slot.push(vec![8, 8], 200, false);
        assert_eq!(o2.dropped_count, 1);
        assert!(o2.request_keyframe);

        // The original IDR is still intact and delivered
        assert_eq!(slot.take().await, Some((vec![7, 7], 100)));
    }

    #[tokio::test]
    async fn latest_frame_slot_close_unblocks_waiter() {
        let slot = Arc::new(LatestFrameSlot::new());
        let slot_w = Arc::clone(&slot);
        let h = tokio::spawn(async move { slot_w.take().await });
        tokio::task::yield_now().await;
        slot.close();
        assert_eq!(h.await.unwrap(), None);
    }

    #[test]
    fn compute_target_size_respects_tiers_and_even_bounds() {
        assert_eq!(compute_target_size(2560, 1440, 0, 0, 0), (2560, 1440));
        assert_eq!(compute_target_size(2560, 1440, 0, 0, 1), (1920, 1080));
        assert_eq!(compute_target_size(2560, 1440, 0, 0, 2), (1280, 720));
        assert_eq!(compute_target_size(2560, 1440, 0, 0, 3), (960, 540));
        // User cap stricter than tier
        assert_eq!(compute_target_size(2560, 1440, 1280, 720, 1), (1280, 720));
        // Odd dimensions rounded down to even
        let (w, h) = compute_target_size(1921, 1081, 0, 0, 0);
        assert_eq!((w % 2, h % 2), (0, 0));
    }

    #[test]
    fn evaluate_bwe_hysteresis_downscale_and_upscale() {
        let t0 = Instant::now();
        let mut down = None;
        let mut up = None;

        // Tier 0 -> 1 requires bps < 1_800_000 sustained for >= 4000ms during active motion
        assert_eq!(
            evaluate_bwe_hysteresis_at(0, 1_500_000, 0.0, true, t0, &mut down, &mut up),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                0,
                1_500_000,
                0.0,
                true,
                t0 + Duration::from_millis(3900),
                &mut down,
                &mut up
            ),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                0,
                1_500_000,
                0.0,
                true,
                t0 + Duration::from_millis(4000),
                &mut down,
                &mut up
            ),
            Some(1)
        );

        // Tier 1 -> 0 requires bps >= 2_200_000 and loss < 0.03 sustained for >= 2500ms
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(
            evaluate_bwe_hysteresis_at(1, 2_400_000, 0.0, true, t1, &mut down, &mut up),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                1,
                2_400_000,
                0.0,
                true,
                t1 + Duration::from_millis(2400),
                &mut down,
                &mut up
            ),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                1,
                2_400_000,
                0.0,
                true,
                t1 + Duration::from_millis(2500),
                &mut down,
                &mut up
            ),
            Some(0)
        );
    }

    #[test]
    fn compute_initial_bitrate_bps_respects_low_and_high_caps() {
        assert_eq!(
            compute_initial_bitrate_bps(15_000_000),
            (15_000_000, 15_000_000)
        );
        assert_eq!(
            compute_initial_bitrate_bps(3_000_000),
            (3_000_000, 3_000_000)
        );
        assert_eq!(
            compute_initial_bitrate_bps(50_000_000),
            (50_000_000, 25_000_000)
        );
        assert_eq!(compute_initial_bitrate_bps(100_000), (300_000, 300_000));
    }

    #[test]
    fn is_mdns_candidate_filters_dot_local() {
        assert!(is_mdns_candidate(
            "candidate:1 1 udp 2113937151 abc-123.local 50000 typ host"
        ));
        assert!(is_mdns_candidate(
            "candidate:1 1 udp 2113937151 ABC.LOCAL 50000 typ host"
        ));
        assert!(!is_mdns_candidate(
            "candidate:1 1 udp 2130706431 192.168.1.3 50000 typ host"
        ));
        assert!(!is_mdns_candidate(
            "candidate:2 1 udp 1694498815 203.0.113.5 55555 typ srflx"
        ));
    }

    #[test]
    fn build_rtc_ice_servers_handles_stun_turn_and_dedup() {
        let (empty, s0, t0) = build_rtc_ice_servers(None, None);
        assert!(empty.is_empty() && !s0 && !t0);

        let legacy = Some(StunServer {
            host: "stun.example.com".into(),
            port: 3478,
        });
        let cfgs = Some(vec![
            IceServerConfig {
                urls: vec!["stun:stun.example.com:3478".into()],
                username: None,
                credential: None,
            },
            IceServerConfig {
                urls: vec!["turn:turn.example.com:3478?transport=udp".into()],
                username: Some("u".into()),
                credential: Some("p".into()),
            },
        ]);
        let (built, has_stun, has_turn) = build_rtc_ice_servers(legacy, cfgs);
        assert_eq!(built.len(), 2); // deduplicated legacy stun_server
        assert!(has_stun && has_turn);
        assert_eq!(built[1].username, "u");
        assert_eq!(built[1].credential, "p");
    }

    #[test]
    fn session_expiry_rules() {
        assert!(is_session_expired(true, 100, 1, 0));
        assert!(!is_session_expired(false, 0, 40, 0));
        assert!(is_session_expired(false, 0, 41, 0));
        assert!(!is_session_expired(false, 100, 120, 30_000));
        assert!(is_session_expired(false, 100, 120, 30_001));
    }

    #[tokio::test]
    async fn latest_frame_slot_concurrent_saturation_stress() {
        let slot = Arc::new(LatestFrameSlot::new());
        let prod_slot = Arc::clone(&slot);
        let prod = tokio::spawn(async move {
            for i in 0..5000u32 {
                let is_kf = i % 25 == 0;
                let payload = vec![if is_kf { 0x65 } else { 0x41 }; 128];
                let _ = prod_slot.push(payload, i * 1500, is_kf);
                if i % 50 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            prod_slot.close();
        });
        let mut received = 0usize;
        while let Some((data, _ts)) = slot.take().await {
            assert_eq!(data.len(), 128);
            received += 1;
        }
        prod.await.unwrap();
        assert!(received > 0);
    }
}
