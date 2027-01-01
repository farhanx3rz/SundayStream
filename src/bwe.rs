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

const TRENDLINE_WINDOW_SIZE: usize = 20;
const TRENDLINE_RAW_WINDOW_SIZE: usize = 40;
const TRENDLINE_SMOOTHING_COEF: f64 = 0.65;
const TRENDLINE_THRESHOLD_GAIN: f64 = 5.0;
const TRENDLINE_MIN_DELTAS: usize = 6;
const TRENDLINE_OVERUSE_TIME_MS: u64 = 50;
const TRENDLINE_OVERUSE_T_STAT: f64 = 4.0;
const TRENDLINE_UNDERUSE_T_STAT: f64 = 3.0;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateControlState {
    Increase,
    Hold,
    Decrease,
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

/// Transport-CC delay-gradient congestion controller (GCC Trendline Filter) with loss safety net.
pub struct DelayBasedBwe {
    target_bps: u32,
    max_bps: u32,
    sent: Vec<TwccSentPacket>,
    twcc_seen: bool,
    cur_group: Option<PacketBurstGroup>,
    prev_group: Option<PacketBurstGroup>,
    first_send_us: Option<i64>,
    base_one_way_us: Option<i64>,
    smoothed_delay_ms: f64,
    delay_hist: VecDeque<(f64, f64)>,
    raw_delay_hist: VecDeque<(f64, f64)>,
    num_of_deltas: usize,
    trendline_slope: f64,
    modified_trend: f64,
    raw_slope: f64,
    raw_se_slope: f64,
    raw_residual_std: f64,
    min_raw_delay_ms: f64,
    threshold_ms: f64,
    last_threshold_update_ms: Option<f64>,
    overuse_since: Option<Instant>,
    rate_state: RateControlState,
    last_increase_at: Option<Instant>,
    last_decrease_at: Option<Instant>,
    ack_window: VecDeque<(i64, usize)>,
    max_ack_recv_us: i64,
    acked_bps: u32,
    acked_bps_valid: bool,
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
            cur_group: None,
            prev_group: None,
            first_send_us: None,
            base_one_way_us: None,
            smoothed_delay_ms: 0.0,
            delay_hist: VecDeque::with_capacity(TRENDLINE_WINDOW_SIZE + 1),
            raw_delay_hist: VecDeque::with_capacity(TRENDLINE_RAW_WINDOW_SIZE + 1),
            num_of_deltas: 0,
            trendline_slope: 0.0,
            modified_trend: 0.0,
            raw_slope: 0.0,
            raw_se_slope: 0.0,
            raw_residual_std: 0.0,
            min_raw_delay_ms: f64::INFINITY,
            threshold_ms: 12.5,
            last_threshold_update_ms: None,
            overuse_since: None,
            rate_state: RateControlState::Increase,
            last_increase_at: None,
            last_decrease_at: None,
            ack_window: VecDeque::with_capacity(256),
            max_ack_recv_us: i64::MIN,
            acked_bps: clamped_init,
            acked_bps_valid: false,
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

                    self.max_ack_recv_us = self.max_ack_recv_us.max(recv_time_us);
                    self.ack_window.push_back((recv_time_us, pkt.bytes));
                    while let Some(&(front_t, _)) = self.ack_window.front() {
                        if self.max_ack_recv_us - front_t > 1_000_000 {
                            self.ack_window.pop_front();
                        } else {
                            break;
                        }
                    }

                    match self.cur_group.as_mut() {
                        Some(g)
                            if (pkt.send_time_us - g.first_send_us).abs()
                                <= TWCC_BURST_WINDOW_US =>
                        {
                            g.last_send_us = pkt.send_time_us;
                            g.last_recv_us = recv_time_us;
                        }
                        _ => {
                            if let Some(finished) = self.cur_group.replace(PacketBurstGroup {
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

        if !self.ack_window.is_empty() {
            let mut min_t = i64::MAX;
            let mut max_t = i64::MIN;
            let mut total_bytes = 0usize;
            for &(t, b) in &self.ack_window {
                min_t = min_t.min(t);
                max_t = max_t.max(t);
                total_bytes += b;
            }
            let span_us = max_t - min_t;
            if span_us >= 100_000 {
                let rate = ((total_bytes as f64 * 8_000_000.0) / (span_us as f64)) as u32;
                self.acked_bps = rate.clamp(BWE_MIN_BPS, BWE_MAX_BPS);
                self.acked_bps_valid = true;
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
                self.rate_state = RateControlState::Decrease;
                self.last_decrease_at = Some(now);
                self.last_increase_at = Some(now);
                self.overuse_since = None;
                let self_cut = ((self.target_bps as f64) * 0.85) as u32;
                if self.acked_bps_valid {
                    let ack_cap = ((self.acked_bps as f64) * 0.85) as u32;
                    self_cut.min(ack_cap.max(BWE_MIN_BPS))
                } else {
                    self_cut
                }
            }
            BandwidthUsage::Underusing => {
                self.rate_state = RateControlState::Hold;
                return None;
            }
            BandwidthUsage::Normal => match self.rate_state {
                RateControlState::Decrease => {
                    self.rate_state = RateControlState::Hold;
                    self.last_increase_at = Some(now);
                    return None;
                }
                RateControlState::Hold => {
                    self.rate_state = RateControlState::Increase;
                    self.last_increase_at = Some(now);
                    return None;
                }
                RateControlState::Increase => {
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
                        let inc = ((self.target_bps as f64) * 0.08 + 150_000.0) * dt_s;
                        let mut candidate = ((self.target_bps as f64) + inc) as u32;
                        if self.acked_bps_valid {
                            let ack_ceil = ((self.acked_bps as f64) * 1.5 + 1_000_000.0) as u32;
                            candidate = candidate.min(ack_ceil);
                        }
                        candidate
                    } else {
                        return None;
                    }
                }
            },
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
                self.rate_state = RateControlState::Decrease;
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
        let first_send = *self.first_send_us.get_or_insert(group.last_send_us);
        let one_way_us = group.last_recv_us - group.last_send_us;
        let base_owd = match self.base_one_way_us {
            Some(b) if one_way_us >= b => b,
            _ => {
                self.base_one_way_us = Some(one_way_us);
                one_way_us
            }
        };
        let Some(prev) = self.prev_group else {
            self.prev_group = Some(group);
            return;
        };

        let send_delta_ms = (group.last_send_us - prev.last_send_us) as f64 / 1000.0;
        let recv_delta_ms = (group.last_recv_us - prev.last_recv_us) as f64 / 1000.0;
        let delay_delta_ms = recv_delta_ms - send_delta_ms;
        if !send_delta_ms.is_finite()
            || send_delta_ms <= 0.0
            || !delay_delta_ms.is_finite()
            || delay_delta_ms.abs() > 2000.0
        {
            return;
        }
        self.prev_group = Some(group);

        let rel_delay_ms = (one_way_us - base_owd) as f64 / 1000.0;
        self.smoothed_delay_ms = TRENDLINE_SMOOTHING_COEF * self.smoothed_delay_ms
            + (1.0 - TRENDLINE_SMOOTHING_COEF) * rel_delay_ms;

        let send_rel_ms = (group.last_send_us - first_send) as f64 / 1000.0;
        self.delay_hist
            .push_back((send_rel_ms, self.smoothed_delay_ms));
        if self.delay_hist.len() > TRENDLINE_WINDOW_SIZE {
            self.delay_hist.pop_front();
        }
        self.raw_delay_hist.push_back((send_rel_ms, rel_delay_ms));
        if self.raw_delay_hist.len() > TRENDLINE_RAW_WINDOW_SIZE {
            self.raw_delay_hist.pop_front();
        }
        self.min_raw_delay_ms = self
            .raw_delay_hist
            .iter()
            .map(|&(_, y)| y)
            .fold(f64::INFINITY, f64::min);
        self.num_of_deltas = self.num_of_deltas.saturating_add(1);

        if self.delay_hist.len() >= TRENDLINE_MIN_DELTAS {
            (self.trendline_slope, _, _) = linear_fit_stats(&self.delay_hist);
            (self.raw_slope, self.raw_se_slope, self.raw_residual_std) =
                linear_fit_stats(&self.raw_delay_hist);
            let count_factor = self.num_of_deltas.min(60) as f64;
            self.modified_trend = count_factor * self.trendline_slope * TRENDLINE_THRESHOLD_GAIN;

            if self.modified_trend.abs() <= self.threshold_ms + 15.0 {
                let dt_ms = self
                    .last_threshold_update_ms
                    .map(|prev_ms| (send_rel_ms - prev_ms).clamp(1.0, 100.0))
                    .unwrap_or(16.7);
                let k = if self.modified_trend.abs() < self.threshold_ms {
                    0.039
                } else {
                    0.0087
                };
                self.threshold_ms = (self.threshold_ms
                    + k * (self.modified_trend.abs() - self.threshold_ms) * (dt_ms / 16.0))
                    .clamp(12.5, 600.0);
            }
            self.last_threshold_update_ms = Some(send_rel_ms);
        }
    }

    fn classify_usage(&mut self, now: Instant) -> BandwidthUsage {
        let noisy = self.raw_residual_std >= 1.0;
        let trend_over = self.modified_trend > self.threshold_ms && self.trendline_slope > 0.0;
        let stat_significant_over = !noisy
            || (self.raw_se_slope > 1e-6
                && (self.raw_slope / self.raw_se_slope) >= TRENDLINE_OVERUSE_T_STAT);
        let sustained_queue = self.raw_delay_hist.len() >= TRENDLINE_RAW_WINDOW_SIZE
            && self.trendline_slope > 0.0
            && (self.smoothed_delay_ms - self.min_raw_delay_ms)
                > (80.0 + 2.5 * self.raw_residual_std);

        if (trend_over && stat_significant_over) || sustained_queue {
            let start = *self.overuse_since.get_or_insert(now);
            if now.saturating_duration_since(start)
                >= Duration::from_millis(TRENDLINE_OVERUSE_TIME_MS)
            {
                return BandwidthUsage::Overusing;
            }
            BandwidthUsage::Normal
        } else if self.modified_trend < -self.threshold_ms {
            let stat_significant_under = !noisy
                || (self.raw_se_slope > 1e-6
                    && ((-self.raw_slope) / self.raw_se_slope) >= TRENDLINE_UNDERUSE_T_STAT);
            self.overuse_since = None;
            if stat_significant_under {
                BandwidthUsage::Underusing
            } else {
                BandwidthUsage::Normal
            }
        } else {
            self.overuse_since = None;
            BandwidthUsage::Normal
        }
    }
}

fn linear_fit_stats(points: &VecDeque<(f64, f64)>) -> (f64, f64, f64) {
    let n = points.len() as f64;
    if n < 3.0 {
        return (0.0, 0.0, 0.0);
    }
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    for &(x, y) in points {
        sum_x += x;
        sum_y += y;
    }
    let mean_x = sum_x / n;
    let mean_y = sum_y / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for &(x, y) in points {
        let dx = x - mean_x;
        let dy = y - mean_y;
        num += dx * dy;
        den += dx * dx;
    }
    if den <= 1e-6 {
        return (0.0, 0.0, 0.0);
    }
    let slope = num / den;
    let intercept = mean_y - slope * mean_x;
    let mut sse = 0.0;
    for &(x, y) in points {
        let err = y - (intercept + slope * x);
        sse += err * err;
    }
    let residual_var = sse / (n - 2.0);
    let residual_std = residual_var.sqrt();
    let se_slope = (residual_var / den).sqrt();
    (slope, se_slope, residual_std)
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

        // Feed bursts 20ms apart at send side, arriving 32ms apart (positive queue growth)
        let mut seq = 1u16;
        for step in 0..14 {
            let send_us = step as i64 * 20_000;
            let base_seq = seq;
            bwe.record_sent(seq, send_us, 1200);
            seq = seq.wrapping_add(1);
            bwe.record_sent(seq, send_us + 500, 1200);
            seq = seq.wrapping_add(1);

            let arr_us = step as i64 * 32_000;
            let ref_units = (arr_us / 64_000) as u32;
            let first_delta = ((arr_us - ref_units as i64 * 64_000) / 250) * 250;
            let fb = TransportLayerCc {
                base_sequence_number: base_seq,
                packet_status_count: 2,
                reference_time: ref_units,
                packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                    packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                    run_length: 2,
                })],
                recv_deltas: vec![
                    RecvDelta {
                        type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                        delta: first_delta,
                    },
                    RecvDelta {
                        type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                        delta: 500,
                    },
                ],
                ..Default::default()
            };
            let _ = bwe.on_twcc_feedback(&fb, t0 + Duration::from_millis(step as u64 * 32));
        }
        assert!(
            bwe.target_bps() < 10_000_000,
            "expected overuse cut below 10 Mbps, got {}",
            bwe.target_bps()
        );
        let cut_bps = bwe.target_bps();

        // Now send clean bursts (20ms send == 20ms arrival) -> Hold -> Increase -> ramp up
        for step in 14..70 {
            let send_us = step as i64 * 20_000;
            let base_seq = seq;
            bwe.record_sent(seq, send_us, 1200);
            seq = seq.wrapping_add(1);
            let arr_us = 13 * 32_000 + (step as i64 - 13) * 20_000;
            let ref_units = (arr_us / 64_000) as u32;
            let first_delta = ((arr_us - ref_units as i64 * 64_000) / 250) * 250;
            let fb = TransportLayerCc {
                base_sequence_number: base_seq,
                packet_status_count: 1,
                reference_time: ref_units,
                packet_chunks: vec![PacketStatusChunk::RunLengthChunk(RunLengthChunk {
                    type_tcc: StatusChunkTypeTcc::RunLengthChunk,
                    packet_status_symbol: SymbolTypeTcc::PacketReceivedSmallDelta,
                    run_length: 1,
                })],
                recv_deltas: vec![RecvDelta {
                    type_tcc_packet: SymbolTypeTcc::PacketReceivedSmallDelta,
                    delta: first_delta,
                }],
                ..Default::default()
            };
            let _ = bwe.on_twcc_feedback(&fb, t0 + Duration::from_millis(500 + step as u64 * 25));
        }
        assert!(
            bwe.target_bps() > cut_bps,
            "expected normal ramp above {}, got {}",
            cut_bps,
            bwe.target_bps()
        );
    }

    struct SimStats {
        final_bps: u32,
        min_bps: u32,
        steady_avg_bps: u32,
        max_queue_delay_ms: f64,
    }

    fn simulate_60fps_link(
        link_bps: u32,
        initial_bps: u32,
        max_bps: u32,
        duration_sec: u32,
    ) -> SimStats {
        simulate_60fps_link_with_jitter(link_bps, initial_bps, max_bps, duration_sec, 0, 0, false)
    }

    fn simulate_60fps_link_with_jitter(
        link_bps: u32,
        initial_bps: u32,
        max_bps: u32,
        duration_sec: u32,
        max_jitter_ms: u32,
        seed: u64,
        fifo_order: bool,
    ) -> SimStats {
        let mut bwe = DelayBasedBwe::new(initial_bps, max_bps);
        let t0 = Instant::now();
        let total_us = duration_sec as i64 * 1_000_000;
        let frame_step_us: i64 = 16_667;
        let one_way_prop_us: i64 = 20_000;
        let pkt_bytes: usize = 1200;

        let mut twcc_seq: u16 = 1;
        let mut bottle_free_us: i64 = 0;
        let mut max_arr_us: i64 = 0;
        let mut max_queue_delay_ms: f64 = 0.0;
        let mut min_bps = initial_bps;
        let mut steady_samples: Vec<u32> = Vec::new();
        let mut rng_state = seed ^ 0x9e37_79b9_7f4a_7c15;

        // Pending packets arriving at receiver: (twcc_seq, arrival_us)
        let mut rx_arrivals: Vec<(u16, i64)> = Vec::new();
        // Pending TWCC feedback packets arriving back at sender: (deliver_us, TransportLayerCc)
        let mut pending_fbs: VecDeque<(i64, TransportLayerCc)> = VecDeque::new();
        let mut next_fb_us: i64 = 50_000;

        for frame_idx in 0..(total_us / frame_step_us) {
            let frame_send_us = frame_idx * frame_step_us;

            // Deliver any TWCC feedback packets that have arrived at the sender by frame_send_us
            while let Some((deliver_us, _)) = pending_fbs.front() {
                if *deliver_us <= frame_send_us {
                    let (d_us, fb) = pending_fbs.pop_front().unwrap();
                    let _ = bwe.on_twcc_feedback(&fb, t0 + Duration::from_micros(d_us as u64));
                    min_bps = min_bps.min(bwe.target_bps());
                } else {
                    break;
                }
            }

            if frame_send_us >= total_us / 2 {
                steady_samples.push(bwe.target_bps());
            }

            let frame_jitter_us = if max_jitter_ms > 0 {
                rng_state ^= rng_state << 13;
                rng_state ^= rng_state >> 7;
                rng_state ^= rng_state << 17;
                (rng_state % (max_jitter_ms as u64 * 1000 + 1)) as i64
            } else {
                0
            };

            // Emit one 60 fps frame worth of RTP packets at current bwe.target_bps()
            let frame_bytes = ((bwe.target_bps() as usize) / 8 / 60).max(pkt_bytes);
            let mut remaining = frame_bytes;
            while remaining > 0 {
                let sz = remaining.min(pkt_bytes);
                remaining -= sz;
                let seq = twcc_seq;
                twcc_seq = twcc_seq.wrapping_add(1);
                bwe.record_sent(seq, frame_send_us, sz);

                let ser_us = ((sz as f64 * 8_000_000.0) / (link_bps as f64)).ceil() as i64;
                let start_tx_us = bottle_free_us.max(frame_send_us);
                let finish_tx_us = start_tx_us + ser_us;
                bottle_free_us = finish_tx_us;

                let queue_delay_ms = (finish_tx_us - frame_send_us) as f64 / 1000.0;
                if queue_delay_ms > max_queue_delay_ms {
                    max_queue_delay_ms = queue_delay_ms;
                }

                let mut arr_us = finish_tx_us + one_way_prop_us + frame_jitter_us;
                if fifo_order && arr_us < max_arr_us {
                    arr_us = max_arr_us;
                }
                max_arr_us = max_arr_us.max(arr_us);
                rx_arrivals.push((seq, arr_us));
            }

            // Emit TWCC feedback every 50ms of receiver time
            while next_fb_us
                <= frame_send_us + one_way_prop_us + max_jitter_ms as i64 * 1000 + 50_000
            {
                rx_arrivals.sort_by_key(|&(seq, arr)| (arr, seq));
                let split_idx = rx_arrivals
                    .iter()
                    .position(|&(_, arr)| arr > next_fb_us)
                    .unwrap_or(rx_arrivals.len());
                if split_idx > 0 {
                    let batch: Vec<(u16, i64)> = rx_arrivals.drain(..split_idx).collect();
                    let min_seq = batch.iter().map(|&(s, _)| s).min().unwrap();
                    let max_seq = batch.iter().map(|&(s, _)| s).max().unwrap();
                    let count = max_seq.wrapping_sub(min_seq) as usize + 1;
                    // Only emit contiguous-window TWCC when span is reasonable
                    if count <= 512 {
                        let first_arr = batch[0].1;
                        let ref_units = (first_arr / 64_000) as u32;
                        let mut prev_q_us = ref_units as i64 * 64_000;
                        let mut deltas = Vec::with_capacity(batch.len());
                        let mut syms = vec![SymbolTypeTcc::PacketNotReceived; count];
                        let mut by_offset: Vec<Option<i64>> = vec![None; count];
                        for (seq, arr_us) in batch {
                            let off = seq.wrapping_sub(min_seq) as usize;
                            by_offset[off] = Some(arr_us);
                        }
                        for (off, maybe_arr) in by_offset.into_iter().enumerate() {
                            if let Some(arr_us) = maybe_arr {
                                let q_us = (arr_us / 250) * 250;
                                let delta_us = q_us - prev_q_us;
                                prev_q_us = q_us;
                                let sym = if (0..=63_750).contains(&delta_us) {
                                    SymbolTypeTcc::PacketReceivedSmallDelta
                                } else {
                                    SymbolTypeTcc::PacketReceivedLargeDelta
                                };
                                syms[off] = sym;
                                deltas.push(RecvDelta {
                                    type_tcc_packet: sym,
                                    delta: delta_us,
                                });
                            }
                        }

                        let fb = TransportLayerCc {
                            base_sequence_number: min_seq,
                            packet_status_count: syms.len() as u16,
                            reference_time: ref_units,
                            packet_chunks: vec![PacketStatusChunk::StatusVectorChunk(
                                StatusVectorChunk {
                                    type_tcc: StatusChunkTypeTcc::StatusVectorChunk,
                                    symbol_size: SymbolSizeTypeTcc::TwoBit,
                                    symbol_list: syms,
                                },
                            )],
                            recv_deltas: deltas,
                            ..Default::default()
                        };
                        pending_fbs.push_back((next_fb_us + one_way_prop_us, fb));
                    }
                }
                next_fb_us += 50_000;
            }
        }

        let steady_avg_bps = if steady_samples.is_empty() {
            bwe.target_bps()
        } else {
            let sum: u64 = steady_samples.iter().map(|&v| v as u64).sum();
            (sum / steady_samples.len() as u64) as u32
        };

        SimStats {
            final_bps: bwe.target_bps(),
            min_bps,
            steady_avg_bps,
            max_queue_delay_ms,
        }
    }

    #[test]
    fn twcc_60fps_10mbps_link_drops_below_link_and_bounds_queue_under_200ms() {
        let stats = simulate_60fps_link(10_000_000, 15_000_000, 15_000_000, 10);
        assert!(
            stats.min_bps < 10_000_000 && stats.steady_avg_bps < 10_000_000,
            "10 Mbps link: min={} steady_avg={} final={} queue={:.1}ms",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps,
            stats.max_queue_delay_ms
        );
        assert!(
            stats.max_queue_delay_ms < 200.0,
            "10 Mbps link queue delay {:.1}ms >= 200ms",
            stats.max_queue_delay_ms
        );
        assert!(
            stats.steady_avg_bps >= 6_500_000,
            "10 Mbps link underutilized: steady_avg={}",
            stats.steady_avg_bps
        );
    }

    #[test]
    fn twcc_60fps_12mbps_link_drops_below_link_and_bounds_queue_under_200ms() {
        let stats = simulate_60fps_link(12_000_000, 15_000_000, 15_000_000, 10);
        assert!(
            stats.min_bps < 12_000_000 && stats.steady_avg_bps < 12_000_000,
            "12 Mbps link: min={} steady_avg={} final={} queue={:.1}ms",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps,
            stats.max_queue_delay_ms
        );
        assert!(
            stats.max_queue_delay_ms < 200.0,
            "12 Mbps link queue delay {:.1}ms >= 200ms",
            stats.max_queue_delay_ms
        );
        assert!(
            stats.steady_avg_bps >= 8_000_000,
            "12 Mbps link underutilized: steady_avg={}",
            stats.steady_avg_bps
        );
    }

    #[test]
    fn twcc_60fps_14mbps_link_drops_below_link_and_bounds_queue_under_200ms() {
        let stats = simulate_60fps_link(14_000_000, 15_000_000, 15_000_000, 10);
        assert!(
            stats.min_bps < 14_000_000 && stats.steady_avg_bps < 14_000_000,
            "14 Mbps link: min={} steady_avg={} final={} queue={:.1}ms",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps,
            stats.max_queue_delay_ms
        );
        assert!(
            stats.max_queue_delay_ms < 200.0,
            "14 Mbps link queue delay {:.1}ms >= 200ms",
            stats.max_queue_delay_ms
        );
        assert!(
            stats.steady_avg_bps >= 9_500_000,
            "14 Mbps link underutilized: steady_avg={}",
            stats.steady_avg_bps
        );
    }

    #[test]
    fn twcc_60fps_20mbps_unconstrained_link_stays_at_15mbps() {
        let stats = simulate_60fps_link(20_000_000, 15_000_000, 15_000_000, 10);
        assert_eq!(stats.final_bps, 15_000_000);
        assert_eq!(stats.min_bps, 15_000_000);
        assert!(
            stats.max_queue_delay_ms < 25.0,
            "20 Mbps unconstrained queue delay {:.1}ms too high",
            stats.max_queue_delay_ms
        );
    }

    #[test]
    fn twcc_60fps_20mbps_with_20ms_jitter_stays_above_12mbps_for_60s() {
        let stats =
            simulate_60fps_link_with_jitter(20_000_000, 15_000_000, 15_000_000, 60, 20, 101, false);
        assert!(
            stats.min_bps > 12_000_000 && stats.final_bps > 12_000_000,
            "20 Mbps + 20ms jitter: min={} steady_avg={} final={}",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps
        );
    }

    #[test]
    fn twcc_60fps_20mbps_with_30ms_jitter_stays_above_12mbps_for_60s() {
        let stats =
            simulate_60fps_link_with_jitter(20_000_000, 15_000_000, 15_000_000, 60, 30, 202, false);
        assert!(
            stats.min_bps > 12_000_000 && stats.final_bps > 12_000_000,
            "20 Mbps + 30ms jitter: min={} steady_avg={} final={}",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps
        );
    }

    #[test]
    fn twcc_60fps_50mbps_with_20ms_jitter_stays_above_12mbps_for_60s() {
        let stats =
            simulate_60fps_link_with_jitter(50_000_000, 15_000_000, 15_000_000, 60, 20, 303, false);
        assert!(
            stats.min_bps > 12_000_000 && stats.final_bps > 12_000_000,
            "50 Mbps + 20ms jitter: min={} steady_avg={} final={}",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps
        );
    }

    #[test]
    fn twcc_60fps_50mbps_with_30ms_jitter_stays_above_12mbps_for_60s() {
        let stats =
            simulate_60fps_link_with_jitter(50_000_000, 15_000_000, 15_000_000, 60, 30, 404, false);
        assert!(
            stats.min_bps > 12_000_000 && stats.final_bps > 12_000_000,
            "50 Mbps + 30ms jitter: min={} steady_avg={} final={}",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps
        );
    }

    #[test]
    fn twcc_60fps_50mbps_with_30ms_fifo_jitter_stays_above_12mbps_for_60s() {
        let stats =
            simulate_60fps_link_with_jitter(50_000_000, 15_000_000, 15_000_000, 60, 30, 505, true);
        assert!(
            stats.min_bps > 12_000_000 && stats.final_bps > 12_000_000,
            "50 Mbps + 30ms FIFO jitter: min={} steady_avg={} final={}",
            stats.min_bps,
            stats.steady_avg_bps,
            stats.final_bps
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
