use std::collections::VecDeque;
use std::time::{Duration, Instant};

use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
    PacketStatusChunk, SymbolTypeTcc, TransportLayerCc,
};
use webrtc::rtp::packet::Packet;

const RTX_HISTORY_SIZE: usize = 1024;
const RTX_HISTORY_MASK: usize = RTX_HISTORY_SIZE - 1;
const RTX_MAX_PER_PACKET: u8 = 4;
const RTX_MAX_AGE: Duration = Duration::from_millis(600);

const TWCC_HISTORY_SIZE: usize = 2048;
const TWCC_HISTORY_MASK: usize = TWCC_HISTORY_SIZE - 1;
const TWCC_BURST_WINDOW_US: i64 = 5_000;
const BWE_MIN_BPS: u32 = 300_000;
const BWE_MAX_BPS: u32 = 50_000_000;

struct HistoryEntry {
    seq: u16,
    packet: Packet,
    sent_at: Instant,
    last_rtx_at: Option<Instant>,
    rtx_count: u8,
}

#[derive(Debug, Default)]
pub struct NackPlan {
    pub packets: Vec<Packet>,
    pub suppressed_by_cooldown: usize,
    pub missing_count: usize,
}

/// Fixed-size ring buffer of recently sent RTP packets for cooldown-gated NACK retransmission.
pub struct RtpSendHistory {
    slots: Vec<Option<HistoryEntry>>,
}

impl RtpSendHistory {
    pub fn new() -> Self {
        let mut slots = Vec::with_capacity(RTX_HISTORY_SIZE);
        slots.resize_with(RTX_HISTORY_SIZE, || None);
        Self { slots }
    }

    pub fn record(&mut self, packet: Packet, now: Instant) {
        let seq = packet.header.sequence_number;
        let idx = (seq as usize) & RTX_HISTORY_MASK;
        self.slots[idx] = Some(HistoryEntry {
            seq,
            packet,
            sent_at: now,
            last_rtx_at: None,
            rtx_count: 0,
        });
    }

    pub fn collect_nack_retransmits(
        &mut self,
        seqs: &[u16],
        now: Instant,
        rtt_ms: f64,
    ) -> NackPlan {
        let cooldown_ms = if rtt_ms.is_finite() && rtt_ms > 0.0 {
            (rtt_ms * 0.5).clamp(20.0, 120.0) as u64
        } else {
            25
        };
        let cooldown = Duration::from_millis(cooldown_ms);
        let mut plan = NackPlan::default();

        for &seq in seqs {
            let idx = (seq as usize) & RTX_HISTORY_MASK;
            let Some(entry) = self.slots[idx].as_mut() else {
                plan.missing_count += 1;
                continue;
            };
            if entry.seq != seq || now.saturating_duration_since(entry.sent_at) > RTX_MAX_AGE {
                plan.missing_count += 1;
                continue;
            }
            if entry.rtx_count >= RTX_MAX_PER_PACKET {
                plan.suppressed_by_cooldown += 1;
                continue;
            }
            if let Some(last) = entry.last_rtx_at {
                if now.saturating_duration_since(last) < cooldown {
                    plan.suppressed_by_cooldown += 1;
                    continue;
                }
            }
            entry.last_rtx_at = Some(now);
            entry.rtx_count = entry.rtx_count.saturating_add(1);
            plan.packets.push(entry.packet.clone());
        }

        plan
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthUsage {
    Normal,
    Underusing,
    Overusing,
}

#[derive(Clone, Copy, Default)]
struct TwccSentPacket {
    seq: u16,
    send_time_us: i64,
    bytes: usize,
    occupied: bool,
}

#[derive(Clone, Copy)]
struct PacketBurstGroup {
    first_send_us: i64,
    last_send_us: i64,
    last_recv_us: i64,
}

/// Transport-CC delay-gradient congestion controller with loss safety net.
pub struct DelayBasedBwe {
    target_bps: u32,
    max_bps: u32,
    sent: Vec<TwccSentPacket>,
    twcc_seen: bool,
    prev_group: Option<PacketBurstGroup>,
    trend_ewma: f64,
    threshold_ms: f64,
    overuse_since: Option<Instant>,
    last_increase_at: Option<Instant>,
    last_decrease_at: Option<Instant>,
    ack_window: VecDeque<(i64, usize)>,
    acked_bps: u32,
    last_recv_time_us: Option<i64>,
}

impl DelayBasedBwe {
    pub fn new(initial_bps: u32, max_bps: u32) -> Self {
        let clamped_max = max_bps.clamp(BWE_MIN_BPS, BWE_MAX_BPS);
        let clamped_init = initial_bps.clamp(BWE_MIN_BPS, clamped_max);
        Self {
            target_bps: clamped_init,
            max_bps: clamped_max,
            sent: vec![TwccSentPacket::default(); TWCC_HISTORY_SIZE],
            twcc_seen: false,
            prev_group: None,
            trend_ewma: 0.0,
            threshold_ms: 12.5,
            overuse_since: None,
            last_increase_at: None,
            last_decrease_at: None,
            ack_window: VecDeque::with_capacity(256),
            acked_bps: clamped_init,
            last_recv_time_us: None,
        }
    }

    pub fn set_max_bitrate(&mut self, max_bps: u32) {
        self.max_bps = max_bps.clamp(BWE_MIN_BPS, BWE_MAX_BPS);
        if self.target_bps > self.max_bps {
            self.target_bps = self.max_bps;
        }
    }

    #[cfg(test)]
    pub fn target_bps(&self) -> u32 {
        self.target_bps
    }

    pub fn record_sent(&mut self, twcc_seq: u16, send_time_us: i64, bytes: usize) {
        let idx = (twcc_seq as usize) & TWCC_HISTORY_MASK;
        self.sent[idx] = TwccSentPacket {
            seq: twcc_seq,
            send_time_us,
            bytes,
            occupied: true,
        };
    }

    pub fn on_twcc_feedback(&mut self, fb: &TransportLayerCc, now: Instant) -> Option<u32> {
        self.twcc_seen = true;
        let symbols = decode_twcc_symbols(fb);
        if symbols.is_empty() {
            return None;
        }

        let mut recv_time_us = (fb.reference_time as i64) * 64_000;
        if let Some(prev_recv) = self.last_recv_time_us {
            // Handle 24-bit reference_time wraparound (~1,073,741 s) cleanly.
            if recv_time_us + 500_000_000 < prev_recv {
                recv_time_us += (1i64 << 24) * 64_000;
            }
        }

        let mut delta_idx = 0usize;
        let mut lost_count = 0usize;
        let mut recv_count = 0usize;
        let mut cur_group: Option<PacketBurstGroup> = None;

        for (offset, sym) in symbols.into_iter().enumerate() {
            let seq = fb.base_sequence_number.wrapping_add(offset as u16);
            match sym {
                SymbolTypeTcc::PacketReceivedSmallDelta
                | SymbolTypeTcc::PacketReceivedLargeDelta => {
                    if let Some(d) = fb.recv_deltas.get(delta_idx) {
                        delta_idx += 1;
                        recv_time_us += d.delta;
                    }
                    recv_count += 1;
                    self.last_recv_time_us = Some(recv_time_us);

                    let idx = (seq as usize) & TWCC_HISTORY_MASK;
                    let pkt = self.sent[idx];
                    if !pkt.occupied || pkt.seq != seq {
                        continue;
                    }

                    self.ack_window.push_back((recv_time_us, pkt.bytes));
                    while let Some(&(front_t, _)) = self.ack_window.front() {
                        if recv_time_us - front_t > 1_000_000 {
                            self.ack_window.pop_front();
                        } else {
                            break;
                        }
                    }

                    match cur_group.as_mut() {
                        Some(g)
                            if (pkt.send_time_us - g.first_send_us).abs()
                                <= TWCC_BURST_WINDOW_US =>
                        {
                            g.last_send_us = pkt.send_time_us;
                            g.last_recv_us = recv_time_us;
                        }
                        _ => {
                            if let Some(finished) = cur_group.replace(PacketBurstGroup {
                                first_send_us: pkt.send_time_us,
                                last_send_us: pkt.send_time_us,
                                last_recv_us: recv_time_us,
                            }) {
                                self.update_delay_gradient(finished);
                            }
                        }
                    }
                }
                SymbolTypeTcc::PacketNotReceived => {
                    lost_count += 1;
                }
                SymbolTypeTcc::PacketReceivedWithoutDelta => {
                    recv_count += 1;
                }
            }
        }
        if let Some(finished) = cur_group {
            self.update_delay_gradient(finished);
        }

        if let (Some(&(t0, _)), Some(&(t1, _))) = (self.ack_window.front(), self.ack_window.back())
        {
            let span_us = t1 - t0;
            if span_us >= 200_000 {
                let total_bytes: usize = self.ack_window.iter().map(|&(_, b)| b).sum();
                let rate = ((total_bytes as f64 * 8_000_000.0) / (span_us as f64)) as u32;
                self.acked_bps = rate.clamp(BWE_MIN_BPS, BWE_MAX_BPS);
            }
        }

        let total = recv_count + lost_count;
        if total == 0 {
            return None;
        }
        let fb_loss = (lost_count as f64) / (total as f64);

        let usage = self.classify_usage(now);
        let min_interval = Duration::from_millis(250);

        let next = match usage {
            BandwidthUsage::Overusing => {
                if self
                    .last_decrease_at
                    .is_some_and(|t| now.saturating_duration_since(t) < min_interval)
                {
                    return None;
                }
                self.last_decrease_at = Some(now);
                let ack_cap = ((self.acked_bps as f64) * 0.85) as u32;
                let self_cut = ((self.target_bps as f64) * 0.85) as u32;
                self_cut.min(ack_cap.max(BWE_MIN_BPS))
            }
            BandwidthUsage::Underusing => return None,
            BandwidthUsage::Normal => {
                if self
                    .last_increase_at
                    .is_some_and(|t| now.saturating_duration_since(t) < min_interval)
                {
                    return None;
                }
                if fb_loss < 0.03 && self.target_bps < self.max_bps {
                    let dt_s = self
                        .last_increase_at
                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                        .unwrap_or(0.25)
                        .clamp(0.1, 1.0);
                    self.last_increase_at = Some(now);
                    let inc = ((self.target_bps as f64) * 0.08 + 200_000.0) * dt_s;
                    ((self.target_bps as f64) + inc) as u32
                } else {
                    return None;
                }
            }
        }
        .clamp(BWE_MIN_BPS, self.max_bps);

        self.target_bps = next;
        Some(next)
    }

    pub fn on_rr_loss(&mut self, loss: f64, now: Instant) -> u32 {
        let min_interval = Duration::from_millis(250);
        if loss >= 0.08 {
            let can_cut = self
                .last_decrease_at
                .is_none_or(|t| now.saturating_duration_since(t) >= min_interval);
            if can_cut {
                let factor = (1.0 - 0.5 * loss).clamp(0.75, 0.90);
                self.target_bps =
                    ((self.target_bps as f64 * factor) as u32).clamp(BWE_MIN_BPS, self.max_bps);
                self.last_decrease_at = Some(now);
            }
        } else if !self.twcc_seen && loss < 0.03 && self.target_bps < self.max_bps {
            let can_inc = self
                .last_increase_at
                .is_none_or(|t| now.saturating_duration_since(t) >= min_interval);
            if can_inc {
                self.target_bps = ((self.target_bps as f64 * 1.18 + 300_000.0) as u32)
                    .clamp(BWE_MIN_BPS, self.max_bps);
                self.last_increase_at = Some(now);
            }
        }
        self.target_bps
    }

    pub fn on_remb(&mut self, remb_bps: u32) -> Option<u32> {
        if self.twcc_seen {
            return None;
        }
        let clamped = remb_bps.clamp(BWE_MIN_BPS, self.max_bps);
        self.target_bps = clamped;
        Some(clamped)
    }

    fn update_delay_gradient(&mut self, group: PacketBurstGroup) {
        if let Some(prev) = self.prev_group.replace(group) {
            let send_delta_ms = (group.last_send_us - prev.last_send_us) as f64 / 1000.0;
            let recv_delta_ms = (group.last_recv_us - prev.last_recv_us) as f64 / 1000.0;
            let delay_delta_ms = recv_delta_ms - send_delta_ms;
            if delay_delta_ms.is_finite() && delay_delta_ms.abs() <= 2000.0 {
                self.trend_ewma = 0.85 * self.trend_ewma + 0.15 * delay_delta_ms;
                let k = if self.trend_ewma.abs() < self.threshold_ms {
                    0.008
                } else {
                    0.02
                };
                self.threshold_ms = (self.threshold_ms
                    + k * (self.trend_ewma.abs() - self.threshold_ms))
                    .clamp(6.0, 40.0);
            }
        }
    }

    fn classify_usage(&mut self, now: Instant) -> BandwidthUsage {
        if self.trend_ewma > self.threshold_ms {
            let start = *self.overuse_since.get_or_insert(now);
            if now.saturating_duration_since(start) >= Duration::from_millis(80) {
                return BandwidthUsage::Overusing;
            }
            BandwidthUsage::Normal
        } else if self.trend_ewma < -self.threshold_ms {
            self.overuse_since = None;
            BandwidthUsage::Underusing
        } else {
            self.overuse_since = None;
            BandwidthUsage::Normal
        }
    }
}

fn decode_twcc_symbols(fb: &TransportLayerCc) -> Vec<SymbolTypeTcc> {
    let target = fb.packet_status_count as usize;
    let mut out = Vec::with_capacity(target);
    for chunk in &fb.packet_chunks {
        if out.len() >= target {
            break;
        }
        match chunk {
            PacketStatusChunk::RunLengthChunk(rl) => {
                let take = (rl.run_length as usize).min(target - out.len());
                out.extend(std::iter::repeat_n(rl.packet_status_symbol, take));
            }
            PacketStatusChunk::StatusVectorChunk(sv) => {
                for &sym in &sv.symbol_list {
                    if out.len() >= target {
                        break;
                    }
                    out.push(sym);
                }
            }
        }
    }
    out
}

/// Content-aware resolution hysteresis that protects static text from collapsing to low resolution.
pub fn evaluate_bwe_hysteresis_at(
    tier: i32,
    bps: u32,
    loss: f64,
    active_motion: bool,
    now: Instant,
    down_since: &mut Option<Instant>,
    up_since: &mut Option<Instant>,
) -> Option<i32> {
    if !active_motion && loss < 0.10 {
        *down_since = None;
    } else {
        let down_thresh = match tier {
            0 => 1_800_000,
            1 => 900_000,
            2 => 500_000,
            _ => 0,
        };
        if tier < 3 && bps < down_thresh {
            *up_since = None;
            let start = *down_since.get_or_insert(now);
            if now.saturating_duration_since(start) >= Duration::from_millis(4000) {
                *down_since = None;
                return Some(tier + 1);
            }
            return None;
        }
        *down_since = None;
    }

    if tier > 0 && loss < 0.03 {
        let up_thresh = match tier {
            3 => 700_000,
            2 => 1_200_000,
            _ => 2_200_000,
        };
        if bps >= up_thresh {
            let start = *up_since.get_or_insert(now);
            if now.saturating_duration_since(start) >= Duration::from_millis(2500) {
                *up_since = None;
                return Some(tier - 1);
            }
            return None;
        }
    }
    *up_since = None;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
        RecvDelta, RunLengthChunk, StatusChunkTypeTcc, StatusVectorChunk, SymbolSizeTypeTcc,
    };
    use webrtc::rtp::header::Header;

    fn make_rtp(seq: u16) -> Packet {
        Packet {
            header: Header {
                sequence_number: seq,
                timestamp: 90_000,
                ..Default::default()
            },
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        }
    }

    #[test]
    fn rtx_history_resends_respects_cooldown_cap_and_reports_missing() {
        let mut hist = RtpSendHistory::new();
        let t0 = Instant::now();
        hist.record(make_rtp(10), t0);
        hist.record(make_rtp(11), t0);

        // First NACK resends 10 and reports 99 as missing
        let p1 = hist.collect_nack_retransmits(&[10, 99], t0 + Duration::from_millis(5), 40.0);
        assert_eq!(p1.packets.len(), 1);
        assert_eq!(p1.packets[0].header.sequence_number, 10);
        assert_eq!(p1.missing_count, 1);

        // Immediate repeat within 20ms cooldown (0.5 * 40ms) is suppressed
        let p2 = hist.collect_nack_retransmits(&[10], t0 + Duration::from_millis(15), 40.0);
        assert!(p2.packets.is_empty());
        assert_eq!(p2.suppressed_by_cooldown, 1);

        // After cooldown passes, resend succeeds up to RTX_MAX_PER_PACKET (4)
        for step in 1..=3 {
            let p = hist.collect_nack_retransmits(
                &[10],
                t0 + Duration::from_millis(5 + step * 25),
                40.0,
            );
            assert_eq!(p.packets.len(), 1);
        }
        // 5th attempt is capped
        let p_cap = hist.collect_nack_retransmits(&[10], t0 + Duration::from_millis(120), 40.0);
        assert!(p_cap.packets.is_empty());
        assert_eq!(p_cap.suppressed_by_cooldown, 1);

        // Expired packet (> 600ms) is reported missing
        let p_old = hist.collect_nack_retransmits(&[11], t0 + Duration::from_millis(650), 40.0);
        assert!(p_old.packets.is_empty());
        assert_eq!(p_old.missing_count, 1);
    }

    #[test]
    fn twcc_chunk_parsing_handles_run_length_and_status_vector_chunks() {
        let fb = TransportLayerCc {
            base_sequence_number: 1,
            packet_status_count: 5,
            packet_chunks: vec![
                PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                    packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                    run_length: 2,
                }),
                PacketStatusChunk::StatusVectorChunk(StatusVectorChunk {
                    type_tcc: StatusChunkTypeTcc::StatusVectorChunk,
                    symbol_size: SymbolSizeTypeTcc::TwoBit,
                    symbol_list: vec![
                        SymbolTypeTcc::PacketNotReceived,
                        SymbolTypeTcc::PacketReceivedLargeDelta,
                        SymbolTypeTcc::PacketReceivedSmallDelta,
                        SymbolTypeTcc::PacketReceivedSmallDelta,
                    ],
                }),
            ],
            ..Default::default()
        };
        let syms = decode_twcc_symbols(&fb);
        assert_eq!(
            syms,
            vec![
                SymbolTypeTcc::PacketReceivedSmallDelta,
                SymbolTypeTcc::PacketReceivedSmallDelta,
                SymbolTypeTcc::PacketNotReceived,
                SymbolTypeTcc::PacketReceivedLargeDelta,
                SymbolTypeTcc::PacketReceivedSmallDelta,
            ]
        );
    }

    #[test]
    fn twcc_delay_bwe_cuts_on_sustained_overuse_holds_on_underuse_and_ramps_on_normal() {
        let mut bwe = DelayBasedBwe::new(10_000_000, 15_000_000);
        let t0 = Instant::now();

        // Feed 10 bursts 20ms apart at send side, but arriving 45ms apart (positive queue growth)
        let mut seq = 1u16;
        for step in 0..10 {
            let send_us = step as i64 * 20_000;
            let base_seq = seq;
            bwe.record_sent(seq, send_us, 1200);
            seq = seq.wrapping_add(1);
            bwe.record_sent(seq, send_us + 500, 1200);
            seq = seq.wrapping_add(1);

            let fb = TransportLayerCc {
                base_sequence_number: base_seq,
                packet_status_count: 2,
                reference_time: (step as u32 * 45_000 / 64_000) + 1,
                packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                    packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                    run_length: 2,
                })],
                recv_deltas: vec![
                    RecvDelta {
                        type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                        delta: if step == 0 { 0 } else { 45_000 },
                    },
                    RecvDelta {
                        type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                        delta: 500,
                    },
                ],
                ..Default::default()
            };
            let _ = bwe.on_twcc_feedback(&fb, t0 + Duration::from_millis(step as u64 * 45));
        }
        assert!(
            bwe.target_bps() < 10_000_000,
            "expected overuse cut below 10 Mbps, got {}",
            bwe.target_bps()
        );
        let cut_bps = bwe.target_bps();

        // Now send clean zero-queue-growth bursts -> Normal ramp back up
        for step in 10..20 {
            let send_us = step as i64 * 20_000;
            let base_seq = seq;
            bwe.record_sent(seq, send_us, 1200);
            seq = seq.wrapping_add(1);
            let fb = TransportLayerCc {
                base_sequence_number: base_seq,
                packet_status_count: 1,
                reference_time: ((step as u32 * 20_000 + 250_000) / 64_000) + 1,
                packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                    packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                    run_length: 1,
                })],
                recv_deltas: vec![RecvDelta {
                    type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                    delta: 5_000,
                }],
                ..Default::default()
            };
            let _ = bwe.on_twcc_feedback(&fb, t0 + Duration::from_millis(500 + step as u64 * 50));
        }
        assert!(
            bwe.target_bps() > cut_bps,
            "expected normal ramp above {}, got {}",
            cut_bps,
            bwe.target_bps()
        );
    }

    #[test]
    fn rr_loss_safety_net_ignores_mild_loss_and_recovers_fast() {
        let mut bwe = DelayBasedBwe::new(8_000_000, 15_000_000);
        let t0 = Instant::now();
        // 5% mild loss should NOT cut bitrate (left to NACK/RTX)
        assert_eq!(bwe.on_rr_loss(0.05, t0), 8_000_000);
        // 10% heavy loss triggers safety cut
        let after_cut = bwe.on_rr_loss(0.10, t0 + Duration::from_millis(300));
        assert!(after_cut < 8_000_000);
        // Clean link (< 3%) recovers
        let recovered = bwe.on_rr_loss(0.01, t0 + Duration::from_millis(600));
        assert!(recovered > after_cut);
    }

    #[test]
    fn bwe_hysteresis_protects_static_text_and_recovers_faster() {
        let t0 = Instant::now();
        let mut down = None;
        let mut up = None;

        // Static screen (!active_motion) with mild loss never downscales even below 1.8 Mbps
        assert_eq!(
            evaluate_bwe_hysteresis_at(0, 1_200_000, 0.02, false, t0, &mut down, &mut up),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                0,
                1_200_000,
                0.02,
                false,
                t0 + Duration::from_millis(5000),
                &mut down,
                &mut up
            ),
            None
        );

        // Active motion below 1.8 Mbps for 4000ms steps down 0 -> 1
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
                t0 + Duration::from_millis(4000),
                &mut down,
                &mut up
            ),
            Some(1)
        );

        // Recovery 1 -> 0 takes 2500ms >= 2.2 Mbps with loss < 3%
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(
            evaluate_bwe_hysteresis_at(1, 2_400_000, 0.01, true, t1, &mut down, &mut up),
            None
        );
        assert_eq!(
            evaluate_bwe_hysteresis_at(
                1,
                2_400_000,
                0.01,
                true,
                t1 + Duration::from_millis(2500),
                &mut down,
                &mut up
            ),
            Some(0)
        );
    }
}
